//! Client side: terminal raw mode, input forwarding and frame output.

use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::{
    self, AttachRequest, C_ATTACH, C_INPUT, C_KILL_SERVER, C_KILL_SESSION, C_LIST, C_RESIZE,
    S_ATTACH_OK, S_DETACHED, S_ERROR, S_OK, S_OUTPUT, S_SESSION_LIST,
};

static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static WINCH_FLAG: AtomicBool = AtomicBool::new(false);
static TERM_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn winch_handler(_: libc::c_int) {
    WINCH_FLAG.store(true, Ordering::SeqCst);
    wake_fd(WAKE_FD.load(Ordering::Relaxed));
}

extern "C" fn term_handler(_: libc::c_int) {
    TERM_FLAG.store(true, Ordering::SeqCst);
    wake_fd(WAKE_FD.load(Ordering::Relaxed));
}

fn wake_fd(fd: RawFd) {
    if fd >= 0 {
        let byte = 1u8;
        unsafe {
            let _ = libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

fn install_handler(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

pub fn terminal_size() -> (u16, u16) {
    for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO] {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if r == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
            return (ws.ws_row, ws.ws_col);
        }
    }
    (24, 80)
}

struct RawMode {
    orig: libc::termios,
    active: bool,
}

impl RawMode {
    fn enter() -> io::Result<Self> {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = orig;
        unsafe {
            libc::cfmakeraw(&mut raw);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
        }
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { orig, active: true })
    }

    fn restore(&mut self) {
        if self.active {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.orig);
            }
            self.active = false;
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        self.restore();
    }
}

fn connect_existing(socket: &Path) -> Result<UnixStream, i32> {
    match UnixStream::connect(socket) {
        Ok(s) => Ok(s),
        Err(_) => {
            eprintln!("somux: no server running");
            Err(1)
        }
    }
}

fn ensure_server(socket: &Path) -> io::Result<UnixStream> {
    if let Ok(s) = UnixStream::connect(socket) {
        return Ok(s);
    }
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .arg("__server")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Reap the daemon if it exits while this client is still attached (for
    // example if it lost a startup race to another server).
    thread::spawn(move || {
        let _ = child.wait();
    });
    let start = Instant::now();
    loop {
        if let Ok(s) = UnixStream::connect(socket) {
            return Ok(s);
        }
        if start.elapsed() > Duration::from_secs(4) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for somux server to start",
            ));
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn read_reply(stream: &mut UnixStream) -> io::Result<Option<protocol::Frame>> {
    protocol::read_frame(stream)
}

#[derive(Default)]
struct DetectedColors {
    fg: Option<[u8; 3]>,
    bg: Option<[u8; 3]>,
}

fn parse_hex_channel(s: &[u8]) -> Option<u8> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        v = v * 16 + d;
    }
    Some(match s.len() {
        1 => (v * 17) as u8,
        2 => v as u8,
        3 => (v >> 4) as u8,
        4 => (v >> 8) as u8,
        _ => return None,
    })
}

fn parse_color_spec(spec: &[u8]) -> Option<[u8; 3]> {
    let s = std::str::from_utf8(spec).ok()?.trim();
    if let Some(hex) = s.strip_prefix("rgb:") {
        let parts: Vec<&str> = hex.split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        Some([
            parse_hex_channel(parts[0].as_bytes())?,
            parse_hex_channel(parts[1].as_bytes())?,
            parse_hex_channel(parts[2].as_bytes())?,
        ])
    } else if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        if b.len() != 6 {
            return None;
        }
        Some([
            parse_hex_channel(&b[0..2])?,
            parse_hex_channel(&b[2..4])?,
            parse_hex_channel(&b[4..6])?,
        ])
    } else {
        None
    }
}

fn parse_osc_color_replies(buf: &[u8], out: &mut DetectedColors) {
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] != 0x1b || buf[i + 1] != b']' {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < buf.len() && buf[j].is_ascii_digit() {
            j += 1;
        }
        if j == i + 2 || j >= buf.len() || buf[j] != b';' {
            i += 1;
            continue;
        }
        let code = &buf[i + 2..j];
        let start = j + 1;
        let mut k = start;
        let mut end = None;
        while k < buf.len() {
            if buf[k] == 0x07 {
                end = Some(k);
                k += 1;
                break;
            }
            if buf[k] == 0x1b && k + 1 < buf.len() && buf[k + 1] == b'\\' {
                end = Some(k);
                k += 2;
                break;
            }
            k += 1;
        }
        let Some(end) = end else {
            break; // Incomplete response; wait for more bytes.
        };
        if let Some(rgb) = parse_color_spec(&buf[start..end]) {
            match code {
                b"10" => out.fg = Some(rgb),
                b"11" => out.bg = Some(rgb),
                _ => {}
            }
        }
        i = k;
    }
}

fn is_light_color(rgb: [u8; 3]) -> bool {
    let lum = 299u32 * rgb[0] as u32 + 587u32 * rgb[1] as u32 + 114u32 * rgb[2] as u32;
    lum > 127_500
}

/// Asks the outer terminal for its default foreground/background colors using
/// OSC 10 / OSC 11 queries. Temporarily puts stdin into raw mode so the reply
/// is readable immediately, then restores the original termios settings.
fn query_terminal_colors() -> DetectedColors {
    let mut out = DetectedColors::default();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } != 0 {
        return out;
    }
    let mut raw = orig;
    unsafe {
        libc::cfmakeraw(&mut raw);
    }
    let raw_set = unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) == 0 };

    let query = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\";
    {
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        let _ = lock.write_all(query);
        let _ = lock.flush();
    }

    let deadline = Instant::now() + Duration::from_millis(120);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        parse_osc_color_replies(&buf, &mut out);
        if out.fg.is_some() && out.bg.is_some() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.duration_since(now).as_millis().min(50) as i32;
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, remaining) };
        if r < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if r == 0 {
            continue;
        }
        if pfd.revents & libc::POLLIN != 0 {
            let mut tmp = [0u8; 256];
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            };
            if n > 0 {
                buf.extend_from_slice(&tmp[..n as usize]);
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
    }
    parse_osc_color_replies(&buf, &mut out);
    if raw_set {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
        }
    }
    out
}

/// Detects the outer terminal's default fg/bg colors for the server, falling
/// back to `COLORFGBG` or a dark default if the terminal doesn't reply.
fn resolve_terminal_colors() -> ([u8; 3], [u8; 3]) {
    let detected = query_terminal_colors();
    let env_light = std::env::var("COLORFGBG").ok().and_then(|v| {
        let last = v.rsplit(';').next()?.trim().parse::<u8>().ok()?;
        Some(last >= 7)
    });
    let light = match detected.bg {
        Some(bg) => is_light_color(bg),
        None => env_light.unwrap_or(false),
    };
    let fg = detected
        .fg
        .unwrap_or(if light { [0, 0, 0] } else { [255, 255, 255] });
    let bg = detected
        .bg
        .unwrap_or(if light { [255, 255, 255] } else { [0, 0, 0] });
    (fg, bg)
}

pub fn cmd_list(socket: &Path) -> i32 {
    let mut stream = match connect_existing(socket) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if protocol::write_frame(&mut stream, C_LIST, &[]).is_err() {
        eprintln!("somux: failed to talk to server");
        return 1;
    }
    match read_reply(&mut stream) {
        Ok(Some(frame)) if frame.kind == S_SESSION_LIST => {
            let text = String::from_utf8_lossy(&frame.payload);
            println!("{text}");
            0
        }
        Ok(Some(frame)) if frame.kind == S_ERROR => {
            eprintln!("somux: {}", String::from_utf8_lossy(&frame.payload));
            1
        }
        _ => {
            eprintln!("somux: bad reply from server");
            1
        }
    }
}

pub fn cmd_kill_session(socket: &Path, name: &str) -> i32 {
    let mut stream = match connect_existing(socket) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if protocol::write_frame(&mut stream, C_KILL_SESSION, name.as_bytes()).is_err() {
        eprintln!("somux: failed to talk to server");
        return 1;
    }
    match read_reply(&mut stream) {
        Ok(Some(frame)) if frame.kind == S_OK => 0,
        Ok(Some(frame)) if frame.kind == S_ERROR => {
            eprintln!("somux: {}", String::from_utf8_lossy(&frame.payload));
            1
        }
        _ => {
            eprintln!("somux: bad reply from server");
            1
        }
    }
}

pub fn cmd_kill_server(socket: &Path) -> i32 {
    let mut stream = match connect_existing(socket) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if protocol::write_frame(&mut stream, C_KILL_SERVER, &[]).is_err() {
        eprintln!("somux: failed to talk to server");
        return 1;
    }
    match read_reply(&mut stream) {
        Ok(Some(frame)) if frame.kind == S_OK => 0,
        Ok(Some(frame)) if frame.kind == S_ERROR => {
            eprintln!("somux: {}", String::from_utf8_lossy(&frame.payload));
            1
        }
        _ => {
            eprintln!("somux: bad reply from server");
            1
        }
    }
}

pub fn cmd_attach(socket: &Path, create: bool, name: Option<String>) -> i32 {
    let is_tty =
        unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 };
    let mut stream = if create {
        if !is_tty {
            eprintln!("somux: not a terminal");
            return 1;
        }
        match ensure_server(socket) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("somux: could not start server: {e}");
                return 1;
            }
        }
    } else {
        // Connect first so that "no server running" is reported even when
        // invoked without a terminal.
        let stream = match connect_existing(socket) {
            Ok(s) => s,
            Err(code) => return code,
        };
        if !is_tty {
            eprintln!("somux: not a terminal");
            return 1;
        }
        stream
    };

    let (rows, cols) = terminal_size();
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()));
    let (fg, bg) = resolve_terminal_colors();
    let req = AttachRequest {
        create,
        rows,
        cols,
        name,
        cwd,
        fg,
        bg,
    };
    if protocol::write_frame(&mut stream, C_ATTACH, &protocol::encode_attach(&req)).is_err() {
        eprintln!("somux: failed to send attach request");
        return 1;
    }
    match read_reply(&mut stream) {
        Ok(Some(frame)) if frame.kind == S_ATTACH_OK => {}
        Ok(Some(frame)) if frame.kind == S_ERROR => {
            eprintln!("somux: {}", String::from_utf8_lossy(&frame.payload));
            return 1;
        }
        _ => {
            eprintln!("somux: bad reply from server");
            return 1;
        }
    }

    // Wake pipe shared by signal handlers and the output thread.
    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        eprintln!("somux: pipe failed: {}", io::Error::last_os_error());
        return 1;
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];
    WAKE_FD.store(write_fd, Ordering::SeqCst);
    WINCH_FLAG.store(false, Ordering::SeqCst);
    TERM_FLAG.store(false, Ordering::SeqCst);

    let mut raw = match RawMode::enter() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("somux: failed to enter raw mode: {e}");
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return 1;
        }
    };

    let stdout = io::stdout();
    {
        let mut out = stdout.lock();
        // Alternate screen, hide cursor, disable auto-wrap, enable SGR mouse
        // reporting (button-event tracking), reset cursor style, clear screen.
        let _ = out.write_all(
            b"\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[?1002h\x1b[?1006h\x1b[0 q\x1b[2J\x1b[H",
        );
        let _ = out.flush();
    }

    install_handler(libc::SIGWINCH, winch_handler);
    install_handler(libc::SIGTERM, term_handler);
    install_handler(libc::SIGHUP, term_handler);
    install_handler(libc::SIGINT, term_handler);
    install_handler(libc::SIGQUIT, term_handler);

    let reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("somux: failed to clone socket: {e}");
            restore_terminal(&mut raw);
            return 1;
        }
    };
    let mut writer_stream = stream;
    let stop = Arc::new(AtomicBool::new(false));
    let cause: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stop_reader = stop.clone();
    let cause_reader = cause.clone();
    let output_handle = thread::spawn(move || {
        output_thread(reader_stream, stop_reader, cause_reader);
        wake_fd(write_fd);
    });

    let mut last_size = (rows, cols);
    let mut self_initiated = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if r < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            self_initiated = true;
            break;
        }
        if TERM_FLAG.swap(false, Ordering::SeqCst) {
            self_initiated = true;
            break;
        }
        if fds[1].revents != 0 {
            drain_fd(read_fd);
            if WINCH_FLAG.swap(false, Ordering::SeqCst) {
                let size = terminal_size();
                if size != last_size {
                    last_size = size;
                    let payload = protocol::encode_size(size.0, size.1);
                    if protocol::write_frame(&mut writer_stream, C_RESIZE, &payload).is_err() {
                        self_initiated = true;
                        break;
                    }
                }
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let mut buf = [0u8; 8192];
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n > 0 {
                if protocol::write_frame(&mut writer_stream, C_INPUT, &buf[..n as usize]).is_err() {
                    self_initiated = true;
                    break;
                }
            } else if n == 0 {
                self_initiated = true;
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                self_initiated = true;
                break;
            }
        } else if fds[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            self_initiated = true;
            break;
        }
    }

    stop.store(true, Ordering::SeqCst);
    let _ = writer_stream.shutdown(Shutdown::Both);
    let _ = output_handle.join();
    WAKE_FD.store(-1, Ordering::SeqCst);
    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }

    restore_terminal(&mut raw);
    if !self_initiated {
        let message = cause.lock().ok().and_then(|g| g.clone());
        if let Some(msg) = message {
            println!("[{msg}]");
        }
    }
    0
}

fn restore_terminal(raw: &mut RawMode) {
    let stdout = io::stdout();
    {
        let mut out = stdout.lock();
        let _ = out.write_all(
            b"\x1b[0m\x1b[?25h\x1b[0 q\x1b[?7h\x1b[?1006l\x1b[?1002l\x1b[?1049l",
        );
        let _ = out.flush();
    }
    raw.restore();
}

fn drain_fd(fd: RawFd) {
    let mut buf = [0u8; 128];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        if (n as usize) < buf.len() {
            break;
        }
    }
}

fn output_thread(mut stream: UnixStream, stop: Arc<AtomicBool>, cause: Arc<Mutex<Option<String>>>) {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    loop {
        match protocol::read_frame(&mut stream) {
            Ok(Some(frame)) => match frame.kind {
                S_OUTPUT => {
                    if out.write_all(&frame.payload).is_err() || out.flush().is_err() {
                        *cause.lock().unwrap() = Some("terminal write failed".to_string());
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                S_DETACHED => {
                    let msg = String::from_utf8_lossy(&frame.payload).to_string();
                    *cause.lock().unwrap() = Some(msg);
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                S_ERROR => {
                    let msg = String::from_utf8_lossy(&frame.payload).to_string();
                    *cause.lock().unwrap() = Some(msg);
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                _ => {}
            },
            Ok(None) | Err(_) => {
                let mut guard = cause.lock().unwrap();
                if guard.is_none() {
                    *guard = Some("server exited".to_string());
                }
                stop.store(true, Ordering::SeqCst);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc_color_specs() {
        assert_eq!(
            parse_color_spec(b"rgb:ffff/ffff/ffff"),
            Some([255, 255, 255])
        );
        assert_eq!(
            parse_color_spec(b"rgb:f4f4/f4f4/f3f3"),
            Some([244, 244, 243])
        );
        assert_eq!(parse_color_spec(b"rgb:f/f/f"), Some([255, 255, 255]));
        assert_eq!(parse_color_spec(b"rgb:00/80/ff"), Some([0, 128, 255]));
        assert_eq!(parse_color_spec(b"#1e1e2e"), Some([0x1e, 0x1e, 0x2e]));
        assert_eq!(parse_color_spec(b"rgb:0000/0000/0000"), Some([0, 0, 0]));
        assert_eq!(parse_color_spec(b"garbage"), None);
    }

    #[test]
    fn parses_osc_color_replies() {
        let mut out = DetectedColors::default();
        parse_osc_color_replies(
            b"prefix\x1b]10;rgb:0000/0000/0000\x1b\\\x1b]11;rgb:ffff/ffff/ffff\x07trailing",
            &mut out,
        );
        assert_eq!(out.fg, Some([0, 0, 0]));
        assert_eq!(out.bg, Some([255, 255, 255]));

        // Incomplete response does not panic; parsing finishes when rest arrives.
        let mut out = DetectedColors::default();
        parse_osc_color_replies(b"\x1b]11;rgb:ffff/ff", &mut out);
        assert_eq!(out.bg, None);
        parse_osc_color_replies(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\", &mut out);
        assert_eq!(out.bg, Some([255, 255, 255]));
    }

    #[test]
    fn light_detection_matches_luminance() {
        assert!(is_light_color([255, 255, 255]));
        assert!(is_light_color([244, 244, 243]));
        assert!(!is_light_color([0, 0, 0]));
        assert!(!is_light_color([0x1e, 0x1e, 0x2e]));
    }
}
