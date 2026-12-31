//! The somux server: owns sessions, buffers, panes and attached clients.

use std::collections::HashMap;
use std::io;
use std::net::Shutdown;
use std::num::NonZeroU16;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::event::{ClientId, Event, PaneId};
use crate::grid::{
    Cell, Color, Cursor, CursorStyle, Grid, Renderer, Style, Symbol, display_width, truncate_width,
};
use crate::input::{self, Decoded, Direction, Key};
use crate::layout::{self, MIN_PANE_HEIGHT, MIN_PANE_WIDTH, Node, Rect, SplitDir};
use crate::protocol::{
    self, C_ATTACH, C_INPUT, C_KILL_SERVER, C_KILL_SESSION, C_LIST, C_RESIZE, Frame, S_ATTACH_OK,
    S_DETACHED, S_ERROR, S_OK, S_OUTPUT, S_SESSION_LIST,
};
use crate::pty::{self, Pty};

const MIN_ROWS: u16 = 4;
const MIN_COLS: u16 = 16;
const MAX_DIM: u16 = 500;
/// Number of scrollback lines retained per pane (tmux's default history-limit).
const SCROLLBACK_LINES: usize = 2000;
const WHEEL_SCROLL_LINES: isize = 5;
// Legacy terminal input has no key-release events, so repeated Ctrl/Alt+arrow
// resizing stays active only while repeated resize sequences keep arriving
// within this idle window.
const RESIZE_MODE_TIMEOUT: Duration = Duration::from_millis(600);

// Monochrome UI palette: black, white and grays only. This applies to the
// multiplexer's own chrome (status bar, separators, popups, prompts); programs
// running inside panes keep their own colors.
const C_BLACK: Color = Color::Rgb(0x00, 0x00, 0x00);
const C_WHITE: Color = Color::Rgb(0xff, 0xff, 0xff);
const C_DARK_GRAY: Color = Color::Rgb(0x66, 0x66, 0x66);
const C_INACTIVE_LINE: Color = Color::Rgb(0xcc, 0xcc, 0xcc);

const C_STATUS_BG: Color = C_BLACK;
const C_TEXT: Color = C_WHITE;
const C_ACCENT: Color = C_WHITE;
const C_TOAST_BG: Color = C_WHITE;
const C_TOAST_FG: Color = C_BLACK;

#[derive(Clone, Copy)]
struct DialogColors {
    bg: Color,
    fg: Color,
    border: Color,
    title: Color,
    dim: Color,
    sel_fg: Color,
    sel_bg: Color,
}

/// Dialog colorscheme: white background with black text/border, dark gray
/// hints, and an inverted (black background, white text) selected row.
const DIALOG_ON_WHITE: DialogColors = DialogColors {
    bg: C_WHITE,
    fg: C_BLACK,
    border: C_BLACK,
    title: C_BLACK,
    dim: C_DARK_GRAY,
    sel_fg: C_WHITE,
    sel_bg: C_BLACK,
};

#[derive(Clone, Copy)]
struct CopyModeState {
    /// Absolute document line from the top of scrollback (0) to the last live
    /// screen row.
    cursor_line: usize,
    cursor_col: u16,
    anchor: Option<(usize, u16)>,
    mouse_drag: bool,
}

#[derive(Clone, Copy)]
enum CopyMove {
    Left,
    Right,
    Up(usize),
    Down(usize),
    Home,
    End,
}

struct Pane {
    pty: Pty,
    parser: vt100::Parser<PaneCallbacks>,
    copy_mode: Option<CopyModeState>,
    active_point: u64,
}

impl Pane {
    fn total_doc_lines(&self) -> usize {
        self.parser.screen().scrollback_len() + self.pty.rows as usize
    }

    fn doc_view_top(&self) -> usize {
        let screen = self.parser.screen();
        screen.scrollback_len().saturating_sub(screen.scrollback())
    }

    fn ensure_copy_cursor_visible(&mut self) {
        let Some(cm) = self.copy_mode else {
            return;
        };
        let screen = self.parser.screen();
        let scrollback_len = screen.scrollback_len();
        let rows = (self.pty.rows as usize).max(1);
        let offset = screen.scrollback();
        let view_top = scrollback_len.saturating_sub(offset);
        let max_line = scrollback_len + rows - 1;
        let line = cm.cursor_line.min(max_line);
        let mut new_top = view_top;
        if line < view_top {
            new_top = line;
        } else if line >= view_top + rows {
            new_top = line + 1 - rows;
        }
        new_top = new_top.min(scrollback_len);
        if new_top != view_top {
            self.parser
                .screen_mut()
                .set_scrollback(scrollback_len - new_top);
        }
    }

    fn start_copy_mode(&mut self) {
        let screen = self.parser.screen();
        let scrollback_len = screen.scrollback_len();
        let rows = (self.pty.rows as usize).max(1);
        let cols = self.pty.cols;
        let total = (scrollback_len + rows).max(1);
        let offset = screen.scrollback();
        let view_top = scrollback_len.saturating_sub(offset);
        let (cursor_line, cursor_col) = if offset == 0 {
            let (row, col) = screen.cursor_position();
            (
                (scrollback_len + row as usize).min(total - 1),
                col.min(cols.saturating_sub(1)),
            )
        } else {
            (view_top.min(total - 1), 0)
        };
        self.copy_mode = Some(CopyModeState {
            cursor_line,
            cursor_col,
            anchor: None,
            mouse_drag: false,
        });
        self.ensure_copy_cursor_visible();
    }

    fn copy_move(&mut self, mv: CopyMove) -> bool {
        let Some(mut cm) = self.copy_mode else {
            return false;
        };
        let total = self.total_doc_lines().max(1);
        let max_line = total - 1;
        let max_col = self.pty.cols.saturating_sub(1);
        let before = (cm.cursor_line, cm.cursor_col);
        match mv {
            CopyMove::Left => cm.cursor_col = cm.cursor_col.saturating_sub(1),
            CopyMove::Right => cm.cursor_col = (cm.cursor_col + 1).min(max_col),
            CopyMove::Up(n) => cm.cursor_line = cm.cursor_line.saturating_sub(n),
            CopyMove::Down(n) => cm.cursor_line = (cm.cursor_line + n).min(max_line),
            CopyMove::Home => cm.cursor_col = 0,
            CopyMove::End => cm.cursor_col = max_col,
        }
        cm.cursor_line = cm.cursor_line.min(max_line);
        cm.cursor_col = cm.cursor_col.min(max_col);
        let changed = (cm.cursor_line, cm.cursor_col) != before;
        self.copy_mode = Some(cm);
        if changed {
            self.ensure_copy_cursor_visible();
        }
        changed
    }

    fn copy_selection_text(&mut self) -> Option<String> {
        let cm = self.copy_mode?;
        let anchor = cm.anchor?;
        let cursor = (cm.cursor_line, cm.cursor_col);
        let (start, end) = if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        let cols = self.pty.cols;
        if cols == 0 {
            return None;
        }
        let rows = self.pty.rows as usize;
        let saved_offset = self.parser.screen().scrollback();
        let max_line = self.parser.screen().scrollback_len() + rows.saturating_sub(1);
        let end_line = end.0.min(max_line);
        let mut out = String::new();
        let mut line_idx = start.0.min(end_line);
        while line_idx <= end_line {
            let (offset, row) = {
                let screen = self.parser.screen();
                let s = screen.scrollback_len();
                if line_idx < s {
                    (s - line_idx, 0u16)
                } else {
                    (0, (line_idx - s) as u16)
                }
            };
            self.parser.screen_mut().set_scrollback(offset);
            let c_start = if line_idx == start.0 { start.1 } else { 0 };
            let c_end = if line_idx == end.0 {
                end.1.min(cols.saturating_sub(1))
            } else {
                cols.saturating_sub(1)
            };
            let mut line = String::new();
            let screen = self.parser.screen();
            let mut c = c_start;
            while c <= c_end {
                if let Some(cell) = screen.cell(row, c)
                    && !cell.is_wide_continuation()
                {
                    let text = cell.contents();
                    if text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(text);
                    }
                }
                if c == u16::MAX {
                    break;
                }
                c += 1;
            }
            out.push_str(line.trim_end_matches(' '));
            if line_idx < end_line {
                out.push('\n');
            }
            line_idx += 1;
        }
        self.parser.screen_mut().set_scrollback(saved_offset);
        Some(out)
    }

    fn scroll_by(&mut self, lines: isize) -> bool {
        let current = self.parser.screen().scrollback();
        let max = self.parser.screen().scrollback_len();
        let next = if lines >= 0 {
            current.saturating_add(lines as usize).min(max)
        } else {
            current.saturating_sub(lines.unsigned_abs())
        };
        if next != current {
            self.parser.screen_mut().set_scrollback(next);
            true
        } else {
            false
        }
    }

    fn scroll_top(&mut self) -> bool {
        let max = self.parser.screen().scrollback_len();
        if self.parser.screen().scrollback() != max {
            self.parser.screen_mut().set_scrollback(max);
            true
        } else {
            false
        }
    }

    fn reset_scroll(&mut self) -> bool {
        if self.parser.screen().scrollback() != 0 {
            self.parser.screen_mut().set_scrollback(0);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
struct TerminalColors {
    fg: [u8; 3],
    bg: [u8; 3],
    light: bool,
}

impl TerminalColors {
    fn from_rgb(fg: [u8; 3], bg: [u8; 3]) -> Self {
        let lum = 299u32 * bg[0] as u32 + 587u32 * bg[1] as u32 + 114u32 * bg[2] as u32;
        Self {
            fg,
            bg,
            light: lum > 127_500,
        }
    }

    fn default_dark() -> Self {
        Self::from_rgb([255, 255, 255], [0, 0, 0])
    }
}

fn osc_rgb(rgb: [u8; 3]) -> String {
    format!(
        "rgb:{:04x}/{:04x}/{:04x}",
        rgb[0] as u16 * 257,
        rgb[1] as u16 * 257,
        rgb[2] as u16 * 257
    )
}

/// Responds to a few common terminal queries so interactive programs don't
/// hang waiting for a reply. Color-scheme aware programs (like OpenCode) ask
/// for the default foreground/background with OSC 10/11 or CSI ?996n to pick
/// a light or dark theme.
struct PaneCallbacks {
    input: Sender<Vec<u8>>,
    colors: Arc<Mutex<TerminalColors>>,
}

impl vt100::Callbacks for PaneCallbacks {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let response: Option<Vec<u8>> = match (c, i1) {
            ('n', None) => {
                let p = params.first().and_then(|x| x.first()).copied().unwrap_or(0);
                match p {
                    5 => Some(b"\x1b[0n".to_vec()),
                    6 => {
                        let (row, col) = screen.cursor_position();
                        Some(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes())
                    }
                    _ => None,
                }
            }
            ('n', Some(b'?')) => {
                let p = params.first().and_then(|x| x.first()).copied().unwrap_or(0);
                if p == 996 {
                    let light = self.colors.lock().map(|c| c.light).unwrap_or(false);
                    Some(if light {
                        b"\x1b[?997;2n".to_vec()
                    } else {
                        b"\x1b[?997;1n".to_vec()
                    })
                } else {
                    None
                }
            }
            ('c', None) => Some(b"\x1b[?1;2c".to_vec()),
            ('c', Some(b'>')) => Some(b"\x1b[>0;0;0c".to_vec()),
            _ => None,
        };
        if let Some(bytes) = response {
            let _ = self.input.send(bytes);
        }
    }

    fn unhandled_osc(&mut self, _screen: &mut vt100::Screen, params: &[&[u8]]) {
        // Queries look like OSC 10 ; ? ST and OSC 11 ; ? ST (or BEL).
        if params.len() < 2 || params[1] != b"?" {
            return;
        }
        let code = match params[0] {
            b"10" => "10",
            b"11" => "11",
            b"12" => "12",
            _ => return,
        };
        let colors = match self.colors.lock() {
            Ok(c) => *c,
            Err(_) => return,
        };
        let rgb = if code == "11" { colors.bg } else { colors.fg };
        let reply = format!("\x1b]{code};{}\x1b\\", osc_rgb(rgb));
        let _ = self.input.send(reply.into_bytes());
    }
}

struct Buffer {
    title: String,
    tree: Node,
    active_pane: PaneId,
    zoomed: bool,
}

struct Session {
    id: u64,
    name: String,
    /// Working directory this session was created in. New buffers, splits,
    /// and sessions started from this session use it unless overridden.
    cwd: Option<PathBuf>,
    buffers: Vec<Buffer>,
    active_buffer: usize,
    rows: u16,
    cols: u16,
    active_seq: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    RenameBuffer,
    RenameSession,
    KillPane,
    KillBuffer,
}

struct Prompt {
    kind: PromptKind,
    input: String,
}

enum Overlay {
    None,
    Prompt(Prompt),
    Chooser { selected: usize },
    BufferChooser { query: String, selected: usize },
    Help,
}

impl Overlay {
    fn is_active(&self) -> bool {
        !matches!(self, Overlay::None)
    }
}

struct Toast {
    text: String,
    expires_at: Instant,
}

enum ClientKind {
    Pending,
    Attached { session_id: u64 },
}

struct Client {
    #[allow(dead_code)]
    id: ClientId,
    stream: UnixStream,
    rows: u16,
    cols: u16,
    last_active: u64,
    kind: ClientKind,
    renderer: Renderer,
    overlay: Overlay,
    buf: Vec<u8>,
    wait_since: Option<Instant>,
    prefix_pending: bool,
    resize_mode: bool,
    resize_deadline: Option<Instant>,
    suppress_mouse_release: bool,
    mouse_drag_pane: Option<PaneId>,
    toast: Option<Toast>,
    dirty: bool,
    closing: bool,
    force_redraw: bool,
}

pub struct Server {
    sessions: Vec<Session>,
    panes: HashMap<PaneId, Pane>,
    clients: HashMap<ClientId, Client>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    next_pane_id: u64,
    next_client_id: u64,
    next_session_id: u64,
    next_active_point: u64,
    seq: u64,
    shell: String,
    hostname: String,
    clipboard: String,
    colors: Arc<Mutex<TerminalColors>>,
    running: bool,
    had_session: bool,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let h = String::from_utf8_lossy(&buf[..end]).trim().to_string();
        if !h.is_empty() {
            return h;
        }
    }
    "somux".to_string()
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn encode_child_mouse(
    ev: input::MouseEvent,
    mode: vt100::MouseProtocolMode,
    enc: vt100::MouseProtocolEncoding,
    x: u16,
    y: u16,
) -> Option<Vec<u8>> {
    let motion = ev.is_motion();
    match mode {
        vt100::MouseProtocolMode::None => return None,
        vt100::MouseProtocolMode::Press => {
            if motion || !ev.press {
                return None;
            }
        }
        vt100::MouseProtocolMode::PressRelease => {
            if motion {
                return None;
            }
        }
        vt100::MouseProtocolMode::ButtonMotion | vt100::MouseProtocolMode::AnyMotion => {}
    }
    match enc {
        vt100::MouseProtocolEncoding::Sgr => {
            let final_c = if ev.press { 'M' } else { 'm' };
            Some(format!("\x1b[<{};{};{}{}", ev.button, x, y, final_c).into_bytes())
        }
        vt100::MouseProtocolEncoding::Default | vt100::MouseProtocolEncoding::Utf8 => {
            let button = if ev.press {
                ev.button
            } else {
                (ev.button & !0x03) | 0x03
            };
            let cb = button.saturating_add(32);
            let xb = x.min(223) as u8 + 32;
            let yb = y.min(223) as u8 + 32;
            Some(vec![0x1b, b'[', b'M', cb, xb, yb])
        }
    }
}

fn make_parser(
    rows: u16,
    cols: u16,
    input: Sender<Vec<u8>>,
    colors: Arc<Mutex<TerminalColors>>,
) -> vt100::Parser<PaneCallbacks> {
    vt100::Parser::new_with_callbacks(
        nz(rows),
        nz(cols),
        SCROLLBACK_LINES,
        PaneCallbacks { input, colors },
    )
}

/// The pane area fills the whole screen except for the one-row status bar at
/// the bottom.
fn pane_area_for_size(rows: u16, cols: u16) -> Rect {
    Rect::new(0, 0, cols.max(1), rows.saturating_sub(1).max(1))
}

fn pane_area(session: &Session) -> Rect {
    pane_area_for_size(session.rows, session.cols)
}

fn client_session_id(client: &Client) -> Option<u64> {
    match client.kind {
        ClientKind::Attached { session_id } => Some(session_id),
        ClientKind::Pending => None,
    }
}

fn make_client(id: ClientId, stream: UnixStream) -> Client {
    Client {
        id,
        stream,
        rows: 0,
        cols: 0,
        last_active: 0,
        kind: ClientKind::Pending,
        renderer: Renderer::new(),
        overlay: Overlay::None,
        buf: Vec::new(),
        wait_since: None,
        prefix_pending: false,
        resize_mode: false,
        resize_deadline: None,
        suppress_mouse_release: false,
        mouse_drag_pane: None,
        toast: None,
        dirty: false,
        closing: false,
        force_redraw: false,
    }
}

extern "C" fn ignore_signal(_: libc::c_int) {}

pub fn run_server() -> io::Result<()> {
    unsafe {
        libc::setsid();
        // Detach from the invoking terminal.
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if devnull >= 0 {
            libc::dup2(devnull, 0);
            libc::dup2(devnull, 1);
            libc::dup2(devnull, 2);
            if devnull > 2 {
                libc::close(devnull);
            }
        }
        for sig in [libc::SIGHUP, libc::SIGPIPE] {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = ignore_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    pty::set_env_var("TERM", "xterm-256color");
    pty::set_env_var("COLORTERM", "truecolor");

    let sock_path = crate::socket_path();
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    if sock_path.exists() {
        match UnixStream::connect(&sock_path) {
            Ok(_) => return Ok(()), // Another server is already running.
            Err(_) => {
                let _ = std::fs::remove_file(&sock_path);
            }
        }
    }
    let listener = UnixListener::bind(&sock_path)?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    let (tx, rx) = mpsc::channel::<Event>();
    let listen_tx = tx.clone();
    thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    if listen_tx.send(Event::NewConnection(stream)).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut server = Server::new(tx, rx);
    server.run();

    for (_, pane) in server.panes.drain() {
        pane.pty.terminate();
    }
    for (_, client) in server.clients.drain() {
        let _ = client.stream.shutdown(Shutdown::Both);
    }
    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

impl Server {
    fn new(tx: Sender<Event>, rx: Receiver<Event>) -> Self {
        Self {
            sessions: Vec::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            tx,
            rx,
            next_pane_id: 1,
            next_client_id: 1,
            next_session_id: 1,
            next_active_point: 1,
            seq: 0,
            shell: pty::default_shell(),
            hostname: hostname(),
            clipboard: String::new(),
            colors: Arc::new(Mutex::new(TerminalColors::default_dark())),
            running: true,
            had_session: false,
        }
    }

    fn run(&mut self) {
        let mut idle_since: Option<Instant> = None;
        while self.running {
            let timeout = if self.clients.values().any(|c| c.dirty) {
                Duration::from_millis(5)
            } else {
                Duration::from_millis(30)
            };
            match self.rx.recv_timeout(timeout) {
                Ok(ev) => self.handle_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // Drain a bounded batch of events so heavy output cannot starve rendering.
            let mut drained = 0;
            while drained < 256 {
                match self.rx.try_recv() {
                    Ok(ev) => {
                        self.handle_event(ev);
                        drained += 1;
                    }
                    Err(_) => break,
                }
            }
            self.tick();
            self.render_dirty();

            if self.had_session && self.sessions.is_empty() && self.clients.is_empty() {
                break;
            }
            if self.sessions.is_empty() && self.clients.is_empty() {
                match idle_since {
                    Some(t) if t.elapsed() >= Duration::from_millis(2000) => break,
                    Some(_) => {}
                    None => idle_since = Some(Instant::now()),
                }
            } else {
                idle_since = None;
            }
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::NewConnection(stream) => self.handle_new_connection(stream),
            Event::ClientFrame { client_id, frame } => {
                if let Some(mut client) = self.clients.remove(&client_id) {
                    self.handle_frame(&mut client, frame);
                    if !client.closing
                        && let ClientKind::Attached { session_id } = client.kind
                        && self.session_index(session_id).is_none()
                    {
                        let _ =
                            protocol::write_frame(&mut client.stream, S_DETACHED, b"session ended");
                        let _ = client.stream.shutdown(Shutdown::Both);
                        client.closing = true;
                    }
                    if client.closing {
                        let attached = client_session_id(&client);
                        let _ = client.stream.shutdown(Shutdown::Both);
                        if let Some(session_id) = attached {
                            self.resize_session_to_latest_client(session_id);
                        }
                    } else {
                        self.clients.insert(client_id, client);
                    }
                }
            }
            Event::ClientDisconnected { client_id } => {
                if let Some(client) = self.clients.remove(&client_id) {
                    let attached = client_session_id(&client);
                    let _ = client.stream.shutdown(Shutdown::Both);
                    if let Some(session_id) = attached {
                        self.resize_session_to_latest_client(session_id);
                    }
                }
            }
            Event::PtyOutput { pane_id, data } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.parser.process(&data);
                }
                let mut sids = Vec::new();
                for s in &self.sessions {
                    if let Some(buffer) = s.buffers.get(s.active_buffer) {
                        let visible = if buffer.zoomed {
                            buffer.active_pane == pane_id
                        } else {
                            buffer.tree.contains(pane_id)
                        };
                        if visible {
                            sids.push(s.id);
                        }
                    }
                }
                for sid in sids {
                    self.mark_session_dirty(sid);
                }
            }
            Event::PtyClosed { pane_id } => {
                self.close_pane(pane_id, false);
            }
            Event::ChildExited { pane_id } => {
                self.close_pane(pane_id, false);
            }
        }
    }

    fn handle_new_connection(&mut self, stream: UnixStream) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        };
        let id = self.next_client_id;
        self.next_client_id += 1;
        let client = make_client(id, stream);
        self.clients.insert(id, client);
        let tx = self.tx.clone();
        thread::spawn(move || client_reader_thread(id, reader_stream, tx));
    }

    fn handle_frame(&mut self, client: &mut Client, frame: Frame) {
        match client.kind {
            ClientKind::Pending => match frame.kind {
                C_ATTACH => self.handle_attach(client, &frame.payload),
                C_LIST => {
                    let text = self.session_list_text();
                    self.send_and_close(client, S_SESSION_LIST, text.as_bytes());
                }
                C_KILL_SESSION => {
                    let name = String::from_utf8_lossy(&frame.payload).trim().to_string();
                    let target = self
                        .sessions
                        .iter()
                        .find(|s| s.name == name)
                        .map(|s| (s.id, s.name.clone()));
                    match target {
                        Some((sid, name)) => {
                            let msg = format!("session {name} killed");
                            if self.kill_session_by_id(sid, &msg) {
                                self.send_and_close(client, S_OK, b"");
                            } else {
                                let err = format!("can't find session: {name}");
                                self.send_and_close(client, S_ERROR, err.as_bytes());
                            }
                        }
                        None => {
                            let err = format!("can't find session: {name}");
                            self.send_and_close(client, S_ERROR, err.as_bytes());
                        }
                    }
                }
                C_KILL_SERVER => self.handle_kill_server(client),
                _ => self.send_and_close(client, S_ERROR, b"expected attach request"),
            },
            ClientKind::Attached { session_id } => match frame.kind {
                C_INPUT => {
                    self.activate_client(client, session_id);
                    client.buf.extend_from_slice(&frame.payload);
                    self.process_client_buffer(client);
                    if client.force_redraw {
                        client.renderer.invalidate();
                        client.dirty = true;
                        client.force_redraw = false;
                    }
                }
                C_RESIZE => {
                    if let Some((rows, cols)) = protocol::decode_size(&frame.payload) {
                        self.handle_resize(client, session_id, rows, cols);
                    }
                }
                _ => {}
            },
        }
    }

    fn send_and_close(&self, client: &mut Client, kind: u8, payload: &[u8]) {
        let _ = protocol::write_frame(&mut client.stream, kind, payload);
        let _ = client.stream.shutdown(Shutdown::Both);
        client.closing = true;
    }

    fn apply_terminal_theme(&self, theme: TerminalColors) {
        if let Ok(mut guard) = self.colors.lock() {
            *guard = theme;
        }
        pty::set_env_var("COLORFGBG", if theme.light { "0;15" } else { "15;0" });
    }

    fn handle_attach(&mut self, client: &mut Client, payload: &[u8]) {
        let Some(req) = protocol::decode_attach(payload) else {
            self.send_and_close(client, S_ERROR, b"bad attach request");
            return;
        };
        let theme = TerminalColors::from_rgb(req.fg, req.bg);
        let rows = req.rows.clamp(MIN_ROWS, MAX_DIM);
        let cols = req.cols.clamp(MIN_COLS, MAX_DIM);

        let result: Result<u64, String> = if req.create {
            // Apply the theme before spawning the initial shell so it inherits
            // the matching COLORFGBG environment variable. Restore it if
            // session creation fails.
            let previous_theme = self.colors.lock().ok().map(|guard| *guard);
            self.apply_terminal_theme(theme);
            let name = req.name.as_ref().map(|n| n.trim().to_string());
            let cwd = req.cwd.as_ref().map(PathBuf::from).filter(|p| p.is_dir());
            let result = self.create_session(name, cwd.as_deref(), rows, cols);
            if result.is_err()
                && let Some(previous) = previous_theme
            {
                self.apply_terminal_theme(previous);
            }
            result
        } else {
            let target = match req.name.as_ref().map(|n| n.trim()) {
                Some(n) => self.sessions.iter().find(|s| s.name == n).map(|s| s.id),
                None => self
                    .sessions
                    .iter()
                    .max_by_key(|s| s.active_seq)
                    .map(|s| s.id),
            };
            match target {
                Some(id) => {
                    // Only change the shared theme once the target exists, so
                    // a failed attach doesn't disturb existing panes.
                    self.apply_terminal_theme(theme);
                    Ok(id)
                }
                None => Err(match req.name.as_ref() {
                    Some(n) => format!("can't find session: {}", n.trim()),
                    None => "no sessions".to_string(),
                }),
            }
        };

        match result {
            Err(msg) => self.send_and_close(client, S_ERROR, msg.as_bytes()),
            Ok(session_id) => {
                if self.session_index(session_id).is_none() {
                    self.send_and_close(client, S_ERROR, b"session disappeared");
                    return;
                }
                client.kind = ClientKind::Attached { session_id };
                client.rows = rows;
                client.cols = cols;
                self.activate_client(client, session_id);
                if let Some(si) = self.session_index(session_id) {
                    self.sessions[si].active_seq = client.last_active;
                }
                client.renderer.invalidate();
                client.dirty = true;
                self.had_session = true;
                if protocol::write_frame(&mut client.stream, S_ATTACH_OK, &[]).is_err() {
                    client.closing = true;
                }
            }
        }
    }

    fn handle_kill_server(&mut self, client: &mut Client) {
        self.send_and_close(client, S_OK, b"");
        let pane_ids: Vec<PaneId> = self.panes.keys().copied().collect();
        for pid in pane_ids {
            if let Some(pane) = self.panes.remove(&pid) {
                pane.pty.terminate();
            }
        }
        let cids: Vec<ClientId> = self.clients.keys().copied().collect();
        for cid in cids {
            if let Some(mut c) = self.clients.remove(&cid) {
                let _ = protocol::write_frame(&mut c.stream, S_DETACHED, b"server exiting");
                let _ = c.stream.shutdown(Shutdown::Both);
            }
        }
        self.sessions.clear();
        self.running = false;
    }

    fn set_session_size(&mut self, session_id: u64, rows: u16, cols: u16) -> bool {
        let Some(si) = self.session_index(session_id) else {
            return false;
        };
        let rows = rows.clamp(MIN_ROWS, MAX_DIM);
        let cols = cols.clamp(MIN_COLS, MAX_DIM);
        if self.sessions[si].rows == rows && self.sessions[si].cols == cols {
            return false;
        }
        self.sessions[si].rows = rows;
        self.sessions[si].cols = cols;
        self.recompute_layout(si);
        self.mark_session_redraw(session_id);
        true
    }

    fn activate_client(&mut self, client: &mut Client, session_id: u64) -> bool {
        self.seq += 1;
        client.last_active = self.seq;
        let changed = self.set_session_size(session_id, client.rows, client.cols);
        if changed {
            client.renderer.invalidate();
            client.dirty = true;
        }
        changed
    }

    fn resize_session_to_latest_client(&mut self, session_id: u64) {
        let Some((rows, cols)) = self
            .clients
            .values()
            .filter(|c| {
                matches!(c.kind, ClientKind::Attached { session_id: sid } if sid == session_id)
            })
            .max_by_key(|c| c.last_active)
            .map(|c| (c.rows, c.cols))
        else {
            return;
        };
        self.set_session_size(session_id, rows, cols);
    }

    fn handle_resize(&mut self, client: &mut Client, session_id: u64, rows: u16, cols: u16) {
        client.rows = rows.clamp(MIN_ROWS, MAX_DIM);
        client.cols = cols.clamp(MIN_COLS, MAX_DIM);
        self.activate_client(client, session_id);
        client.renderer.invalidate();
        client.dirty = true;
    }

    fn session_index(&self, session_id: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == session_id)
    }

    fn mark_session_dirty(&mut self, session_id: u64) {
        for client in self.clients.values_mut() {
            if matches!(client.kind, ClientKind::Attached { session_id: sid } if sid == session_id)
            {
                client.dirty = true;
            }
        }
    }

    fn mark_session_redraw(&mut self, session_id: u64) {
        for client in self.clients.values_mut() {
            if matches!(client.kind, ClientKind::Attached { session_id: sid } if sid == session_id)
            {
                client.renderer.invalidate();
                client.dirty = true;
            }
        }
    }

    fn session_list_text(&self) -> String {
        let mut lines = Vec::new();
        for s in &self.sessions {
            let attached = self
                .clients
                .values()
                .filter(
                    |c| matches!(c.kind, ClientKind::Attached { session_id } if session_id == s.id),
                )
                .count();
            let buffer_word = if s.buffers.len() == 1 {
                "buffer"
            } else {
                "buffers"
            };
            lines.push(format!(
                "{}: {} {} ({} attached)",
                s.name,
                s.buffers.len(),
                buffer_word,
                attached
            ));
        }
        if lines.is_empty() {
            "no sessions".to_string()
        } else {
            lines.join("\n")
        }
    }

    fn create_session(
        &mut self,
        name: Option<String>,
        cwd: Option<&Path>,
        rows: u16,
        cols: u16,
    ) -> Result<u64, String> {
        let rows = rows.clamp(MIN_ROWS, MAX_DIM);
        let cols = cols.clamp(MIN_COLS, MAX_DIM);
        let name = match name {
            Some(n) => {
                let n = n.trim().to_string();
                if n.is_empty() {
                    return Err("session name cannot be empty".into());
                }
                if n.chars().any(|c| c.is_control()) {
                    return Err("invalid session name".into());
                }
                if self.sessions.iter().any(|s| s.name == n) {
                    return Err(format!("duplicate session: {n}"));
                }
                n
            }
            None => {
                let base = self.hostname.clone();
                let mut candidate = base.clone();
                let mut i = 1u64;
                while self.sessions.iter().any(|s| s.name == candidate) {
                    candidate = format!("{base}-{i}");
                    i += 1;
                }
                candidate
            }
        };
        let title = pty::shell_title(&self.shell);
        let area = pane_area_for_size(rows, cols);
        let session_cwd = cwd.map(|p| p.to_path_buf());
        let pid = self
            .spawn_pane_at(area.h, area.w, session_cwd.clone())
            .map_err(|e| format!("failed to start shell: {e}"))?;
        let id = self.next_session_id;
        self.next_session_id += 1;
        self.seq += 1;
        let active_seq = self.seq;
        let buffer = Buffer {
            title,
            tree: Node::leaf(pid),
            active_pane: pid,
            zoomed: false,
        };
        self.sessions.push(Session {
            id,
            name,
            cwd: session_cwd,
            buffers: vec![buffer],
            active_buffer: 0,
            rows,
            cols,
            active_seq,
        });
        self.had_session = true;
        Ok(id)
    }

    fn spawn_pane_at(&mut self, rows: u16, cols: u16, cwd: Option<PathBuf>) -> io::Result<PaneId> {
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        let rows = rows.max(1);
        let cols = cols.max(1);
        let pty = Pty::spawn(rows, cols, cwd.as_deref(), &self.shell, self.tx.clone(), id)?;
        let input = pty.input_sender();
        let parser = make_parser(rows, cols, input, self.colors.clone());
        let active_point = self.next_active_point;
        self.next_active_point += 1;
        self.panes.insert(
            id,
            Pane {
                pty,
                parser,
                copy_mode: None,
                active_point,
            },
        );
        Ok(id)
    }

    fn touch_pane(&mut self, pane_id: PaneId) {
        let point = self.next_active_point;
        self.next_active_point += 1;
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.active_point = point;
        }
    }

    fn recompute_layout(&mut self, si: usize) {
        let area = pane_area(&self.sessions[si]);
        let mut sizes: Vec<(PaneId, u16, u16)> = Vec::new();
        for buffer in &self.sessions[si].buffers {
            if buffer.zoomed {
                sizes.push((buffer.active_pane, area.h.max(1), area.w.max(1)));
            } else {
                for (id, rect) in layout::collect(&buffer.tree, area).panes {
                    sizes.push((id, rect.h.max(1), rect.w.max(1)));
                }
            }
        }
        for (pid, rows, cols) in sizes {
            if let Some(pane) = self.panes.get_mut(&pid)
                && (pane.pty.rows != rows || pane.pty.cols != cols)
            {
                pane.pty.resize(rows, cols);
                pane.parser.set_size(nz(rows), nz(cols));
            }
        }
    }

    fn session_cwd(&self, session_id: u64) -> Option<PathBuf> {
        let si = self.session_index(session_id)?;
        self.sessions[si].cwd.clone()
    }

    fn new_buffer(&mut self, session_id: u64) -> Result<(), String> {
        let si = self
            .session_index(session_id)
            .ok_or_else(|| "session no longer exists".to_string())?;
        let cwd = self.sessions[si].cwd.clone();
        let title = pty::shell_title(&self.shell);
        let area = pane_area(&self.sessions[si]);
        let pid = self
            .spawn_pane_at(area.h, area.w, cwd)
            .map_err(|e| format!("failed to start shell: {e}"))?;
        let session = &mut self.sessions[si];
        let old_active = session.active_buffer;
        if let Some(old) = session.buffers.get_mut(old_active) {
            old.zoomed = false;
        }
        session.buffers.push(Buffer {
            title,
            tree: Node::leaf(pid),
            active_pane: pid,
            zoomed: false,
        });
        session.active_buffer = session.buffers.len() - 1;
        self.recompute_layout(si);
        self.mark_session_redraw(session_id);
        Ok(())
    }

    fn split_active_pane(&mut self, session_id: u64, dir: SplitDir) -> Result<(), String> {
        let si = self
            .session_index(session_id)
            .ok_or_else(|| "session no longer exists".to_string())?;
        let area = pane_area(&self.sessions[si]);
        let (active_pane, active_rect) = {
            let s = &self.sessions[si];
            let buffer = s.buffers.get(s.active_buffer).ok_or("no active buffer")?;
            let layout = layout::collect(&buffer.tree, area);
            let rect = layout
                .panes
                .iter()
                .find(|(id, _)| *id == buffer.active_pane)
                .map(|(_, r)| *r)
                .ok_or("no active pane")?;
            (buffer.active_pane, rect)
        };
        let sp = layout::split_rect_half(active_rect, dir)
            .ok_or_else(|| "not enough room to split pane".to_string())?;
        let ok = match dir {
            SplitDir::SideBySide => sp.first.w >= MIN_PANE_WIDTH && sp.second.w >= MIN_PANE_WIDTH,
            SplitDir::Stacked => sp.first.h >= MIN_PANE_HEIGHT && sp.second.h >= MIN_PANE_HEIGHT,
        };
        if !ok {
            return Err("not enough room to split pane".to_string());
        }
        let new_rect = sp.second;
        let cwd = self.sessions[si].cwd.clone();
        let pid = self
            .spawn_pane_at(new_rect.h, new_rect.w, cwd)
            .map_err(|e| format!("failed to start shell: {e}"))?;
        let session = &mut self.sessions[si];
        let buffer = session
            .buffers
            .get_mut(session.active_buffer)
            .ok_or("no active buffer")?;
        buffer.zoomed = false;
        buffer.tree.split_leaf(active_pane, dir, pid);
        buffer.active_pane = pid;
        self.recompute_layout(si);
        self.mark_session_redraw(session_id);
        Ok(())
    }

    fn toggle_zoom(&mut self, session_id: u64) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let session = &mut self.sessions[si];
        let Some(buffer) = session.buffers.get_mut(session.active_buffer) else {
            return;
        };
        let mut leaves = Vec::new();
        buffer.tree.leaves(&mut leaves);
        if leaves.len() <= 1 {
            return;
        }
        buffer.zoomed = !buffer.zoomed;
        self.recompute_layout(si);
        self.mark_session_redraw(session_id);
    }

    fn focus_pane_direction(&mut self, session_id: u64, dir: Direction) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let area = pane_area(&self.sessions[si]);
        let session = &mut self.sessions[si];
        let Some(buffer) = session.buffers.get_mut(session.active_buffer) else {
            return;
        };
        if buffer.zoomed {
            return;
        }
        let layout = layout::collect(&buffer.tree, area);
        let Some((_, active)) = layout
            .panes
            .iter()
            .find(|(id, _)| *id == buffer.active_pane)
        else {
            return;
        };
        let active = *active;
        let overlap_y = |r: &Rect| r.y < active.y + active.h && active.y < r.y + r.h;
        let overlap_x = |r: &Rect| r.x < active.x + active.w && active.x < r.x + r.w;
        // Twice the centers, to stay in integer math.
        let active_cx2 = active.x as i32 * 2 + active.w as i32;
        let active_cy2 = active.y as i32 * 2 + active.h as i32;
        let mut best: Option<(u32, u64, u32, PaneId)> = None;
        for (id, r) in &layout.panes {
            if *id == buffer.active_pane {
                continue;
            }
            let active_point = self.panes.get(id).map_or(0, |pane| pane.active_point);
            let r_cx2 = r.x as i32 * 2 + r.w as i32;
            let r_cy2 = r.y as i32 * 2 + r.h as i32;
            let (ok, gap, secondary) = match dir {
                Direction::Left => {
                    if r.x + r.w <= active.x && overlap_y(r) {
                        (
                            true,
                            (active.x - (r.x + r.w)) as u32,
                            (active_cy2 - r_cy2).unsigned_abs(),
                        )
                    } else {
                        (false, 0, 0)
                    }
                }
                Direction::Right => {
                    if r.x >= active.x + active.w && overlap_y(r) {
                        (
                            true,
                            (r.x - (active.x + active.w)) as u32,
                            (active_cy2 - r_cy2).unsigned_abs(),
                        )
                    } else {
                        (false, 0, 0)
                    }
                }
                Direction::Up => {
                    if r.y + r.h <= active.y && overlap_x(r) {
                        (
                            true,
                            (active.y - (r.y + r.h)) as u32,
                            (active_cx2 - r_cx2).unsigned_abs(),
                        )
                    } else {
                        (false, 0, 0)
                    }
                }
                Direction::Down => {
                    if r.y >= active.y + active.h && overlap_x(r) {
                        (
                            true,
                            (r.y - (active.y + active.h)) as u32,
                            (active_cx2 - r_cx2).unsigned_abs(),
                        )
                    } else {
                        (false, 0, 0)
                    }
                }
            };
            if ok {
                let better = match best {
                    None => true,
                    Some((best_gap, best_point, best_secondary, _)) => {
                        gap < best_gap
                            || (gap == best_gap
                                && (active_point > best_point
                                    || (active_point == best_point
                                        && secondary < best_secondary)))
                    }
                };
                if better {
                    best = Some((gap, active_point, secondary, *id));
                }
            }
        }
        if let Some((_, _, _, target)) = best {
            buffer.active_pane = target;
            self.mark_session_dirty(session_id);
            self.touch_pane(target);
        }
    }

    fn focus_next_pane(&mut self, session_id: u64) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let session = &mut self.sessions[si];
        let Some(buffer) = session.buffers.get_mut(session.active_buffer) else {
            return;
        };
        let mut leaves = Vec::new();
        buffer.tree.leaves(&mut leaves);
        if leaves.len() <= 1 {
            return;
        }
        let pos = leaves
            .iter()
            .position(|id| *id == buffer.active_pane)
            .unwrap_or(0);
        let target = leaves[(pos + 1) % leaves.len()];
        buffer.active_pane = target;
        self.mark_session_dirty(session_id);
        self.touch_pane(target);
    }

    fn resize_active_pane(&mut self, session_id: u64, dir: Direction) -> bool {
        let Some(si) = self.session_index(session_id) else {
            return false;
        };
        let session = &mut self.sessions[si];
        let Some(buffer) = session.buffers.get_mut(session.active_buffer) else {
            return false;
        };
        let (split_dir, delta) = match dir {
            Direction::Left => (SplitDir::SideBySide, -1),
            Direction::Right => (SplitDir::SideBySide, 1),
            Direction::Up => (SplitDir::Stacked, -1),
            Direction::Down => (SplitDir::Stacked, 1),
        };
        if buffer
            .tree
            .adjust_ratio(buffer.active_pane, split_dir, delta)
        {
            self.recompute_layout(si);
            self.mark_session_redraw(session_id);
            true
        } else {
            false
        }
    }

    fn select_buffer_index(&mut self, session_id: u64, idx: usize) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let len = self.sessions[si].buffers.len();
        if idx >= len {
            return;
        }
        let session = &mut self.sessions[si];
        let old = session.active_buffer;
        if old == idx {
            return;
        }
        if let Some(buffer) = session.buffers.get_mut(old) {
            buffer.zoomed = false;
        }
        session.active_buffer = idx;
        self.recompute_layout(si);
        self.mark_session_redraw(session_id);
    }

    fn select_buffer_relative(&mut self, session_id: u64, delta: isize) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let len = self.sessions[si].buffers.len();
        if len <= 1 {
            return;
        }
        let cur = self.sessions[si].active_buffer as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.select_buffer_index(session_id, next);
    }

    fn close_pane(&mut self, pane_id: PaneId, kill_child: bool) {
        let Some(pane) = self.panes.remove(&pane_id) else {
            return;
        };
        if kill_child {
            pane.pty.terminate();
        }
        drop(pane);

        let mut found: Option<(usize, usize)> = None;
        'outer: for (si, s) in self.sessions.iter().enumerate() {
            for (ti, t) in s.buffers.iter().enumerate() {
                if t.tree.contains(pane_id) {
                    found = Some((si, ti));
                    break 'outer;
                }
            }
        }
        let Some((si, ti)) = found else {
            return;
        };
        let session_id = self.sessions[si].id;
        let mut session_ended = false;
        let mut activated_pane = None;
        {
            let session = &mut self.sessions[si];
            let buffer = &mut session.buffers[ti];
            let is_only_leaf = matches!(buffer.tree, Node::Leaf(id) if id == pane_id);
            if is_only_leaf {
                session.buffers.remove(ti);
                if session.buffers.is_empty() {
                    session_ended = true;
                } else if session.active_buffer > ti {
                    session.active_buffer -= 1;
                } else if session.active_buffer >= session.buffers.len() {
                    session.active_buffer = session.buffers.len() - 1;
                }
            } else {
                let sibling = buffer.tree.sibling_leaf(pane_id);
                buffer.tree.remove_leaf(pane_id);
                if buffer.active_pane == pane_id {
                    if let Some(next) = sibling.or_else(|| buffer.tree.first_leaf()) {
                        buffer.active_pane = next;
                        activated_pane = Some(next);
                    }
                    buffer.zoomed = false;
                }
                if !buffer.tree.contains(buffer.active_pane)
                    && let Some(next) = buffer.tree.first_leaf()
                {
                    buffer.active_pane = next;
                    activated_pane = Some(next);
                }
                if matches!(buffer.tree, Node::Leaf(_)) {
                    buffer.zoomed = false;
                }
            }
        }
        if session_ended {
            let name = self.sessions[si].name.clone();
            self.sessions.remove(si);
            self.detach_session_clients(session_id, &format!("session {name} ended"));
        } else {
            if let Some(pane_id) = activated_pane {
                self.touch_pane(pane_id);
            }
            self.recompute_layout(si);
            self.mark_session_redraw(session_id);
        }
    }

    fn remove_buffer(&mut self, si: usize, ti: usize) {
        if si >= self.sessions.len() || ti >= self.sessions[si].buffers.len() {
            return;
        }
        let session_id = self.sessions[si].id;
        let mut leaves = Vec::new();
        self.sessions[si].buffers[ti].tree.leaves(&mut leaves);
        for pid in leaves {
            if let Some(pane) = self.panes.remove(&pid) {
                pane.pty.terminate();
            }
        }
        let session = &mut self.sessions[si];
        session.buffers.remove(ti);
        if session.buffers.is_empty() {
            let name = session.name.clone();
            self.sessions.remove(si);
            self.detach_session_clients(session_id, &format!("session {name} ended"));
        } else {
            if session.active_buffer > ti {
                session.active_buffer -= 1;
            } else if session.active_buffer >= session.buffers.len() {
                session.active_buffer = session.buffers.len() - 1;
            }
            self.recompute_layout(si);
            self.mark_session_redraw(session_id);
        }
    }

    fn kill_session_by_id(&mut self, session_id: u64, msg: &str) -> bool {
        let Some(si) = self.session_index(session_id) else {
            return false;
        };
        let mut leaves = Vec::new();
        for buffer in &self.sessions[si].buffers {
            buffer.tree.leaves(&mut leaves);
        }
        for pid in leaves {
            if let Some(pane) = self.panes.remove(&pid) {
                pane.pty.terminate();
            }
        }
        self.sessions.remove(si);
        self.detach_session_clients(session_id, msg);
        true
    }

    fn detach_session_clients(&mut self, session_id: u64, msg: &str) {
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| {
                matches!(c.kind, ClientKind::Attached { session_id: sid } if sid == session_id)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(mut c) = self.clients.remove(&id) {
                let _ = protocol::write_frame(&mut c.stream, S_DETACHED, msg.as_bytes());
                let _ = c.stream.shutdown(Shutdown::Both);
            }
        }
    }

    fn switch_client_session(&mut self, client: &mut Client, target_id: u64) {
        if self.session_index(target_id).is_none() {
            return;
        }
        let old_session = client_session_id(client);
        client.kind = ClientKind::Attached {
            session_id: target_id,
        };
        self.activate_client(client, target_id);
        if let Some(si) = self.session_index(target_id) {
            self.sessions[si].active_seq = client.last_active;
        }
        if let Some(old) = old_session
            && old != target_id
        {
            self.resize_session_to_latest_client(old);
        }
        client.renderer.invalidate();
        client.dirty = true;
        client.overlay = Overlay::None;
        client.prefix_pending = false;
        client.mouse_drag_pane = None;
    }

    fn toast(&self, client: &mut Client, text: &str) {
        client.toast = Some(Toast {
            text: text.to_string(),
            expires_at: Instant::now() + Duration::from_millis(2000),
        });
        client.dirty = true;
    }

    fn process_client_buffer(&mut self, client: &mut Client) {
        loop {
            if client.closing {
                break;
            }
            if client.overlay.is_active() || client.prefix_pending {
                let was_overlay = client.overlay.is_active();
                match input::decode_key(&client.buf) {
                    Decoded::Key { key, consumed } => {
                        client.buf.drain(..consumed);
                        client.wait_since = None;
                        self.handle_key(client, key);
                        if was_overlay {
                            // Prompt typing / fuzzy filtering / chooser movement
                            // only needs a diff update, not a full-screen clear.
                            client.dirty = true;
                        } else {
                            client.force_redraw = true;
                            client.dirty = true;
                        }
                    }
                    Decoded::Incomplete => {
                        if client.buf.first() == Some(&0x1b) && client.wait_since.is_none() {
                            client.wait_since = Some(Instant::now());
                        }
                        break;
                    }
                }
            } else if client.resize_mode {
                let Some(&first) = client.buf.first() else {
                    break;
                };
                if first != 0x1b {
                    // Any non-escape byte (including the prefix key) exits
                    // resize mode and is processed normally.
                    client.resize_mode = false;
                    client.resize_deadline = None;
                    client.wait_since = None;
                    continue;
                }
                match input::decode_key(&client.buf) {
                    Decoded::Key { key, consumed } => {
                        client.wait_since = None;
                        match key {
                            Key::Arrow(dir, mods) if mods.ctrl || mods.alt => {
                                // Sticky resize: keep intercepting repeated
                                // Ctrl/Alt+arrows without the prefix key, and
                                // extend the idle window for more taps.
                                client.buf.drain(..consumed);
                                client.resize_deadline = Some(Instant::now() + RESIZE_MODE_TIMEOUT);
                                if let Some(sid) = client_session_id(client)
                                    && self.resize_active_pane(sid, dir)
                                {
                                    client.force_redraw = true;
                                    client.dirty = true;
                                }
                            }
                            Key::Mouse(ev) => {
                                client.buf.drain(..consumed);
                                client.resize_mode = false;
                                client.resize_deadline = None;
                                if let Some(sid) = client_session_id(client) {
                                    self.handle_mouse_event(client, sid, ev);
                                }
                            }
                            _ => {
                                // Every other key/sequence exits resize mode
                                // and goes to the pane unchanged.
                                let raw: Vec<u8> = client.buf.drain(..consumed).collect();
                                client.resize_mode = false;
                                client.resize_deadline = None;
                                if let Some(sid) = client_session_id(client)
                                    && self.write_active_pane(sid, &raw)
                                {
                                    client.dirty = true;
                                }
                            }
                        }
                    }
                    Decoded::Incomplete => {
                        if client.wait_since.is_none() {
                            client.wait_since = Some(Instant::now());
                        }
                        break;
                    }
                }
            } else if let Some(copy_pane) =
                client_session_id(client).and_then(|sid| self.active_copy_mode_pane(sid))
            {
                if client.buf.is_empty() {
                    break;
                }
                match input::decode_key(&client.buf) {
                    Decoded::Key { key, consumed } => {
                        client.buf.drain(..consumed);
                        client.wait_since = None;
                        if let Key::Mouse(ev) = key {
                            if let Some(sid) = client_session_id(client) {
                                self.handle_mouse_event(client, sid, ev);
                            }
                        } else {
                            self.handle_copy_mode_key(client, copy_pane, key);
                        }
                    }
                    Decoded::Incomplete => {
                        if client.wait_since.is_none() {
                            client.wait_since = Some(Instant::now());
                        }
                        break;
                    }
                }
            } else {
                // Normal mode: forward raw bytes, intercepting only the
                // prefix key (0x01) and SGR/X10 mouse sequences.
                let prefix_pos = client.buf.iter().position(|&b| b == 0x01);
                let sgr_pos = find_subslice(&client.buf, b"\x1b[<");
                let x10_pos = find_subslice(&client.buf, b"\x1b[M");
                let mouse_pos = match (sgr_pos, x10_pos) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let special = match (prefix_pos, mouse_pos) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let Some(pos) = special else {
                    let all = std::mem::take(&mut client.buf);
                    if !all.is_empty()
                        && let Some(sid) = client_session_id(client)
                        && self.write_active_pane(sid, &all)
                    {
                        client.dirty = true;
                    }
                    break;
                };
                if pos > 0 {
                    let chunk: Vec<u8> = client.buf.drain(..pos).collect();
                    if let Some(sid) = client_session_id(client)
                        && self.write_active_pane(sid, &chunk)
                    {
                        client.dirty = true;
                    }
                }
                if client.buf.first() == Some(&0x01) {
                    client.buf.remove(0);
                    client.prefix_pending = true;
                    client.wait_since = None;
                    // Only the status-bar prefix indicator changes; the
                    // renderer diff handles it without a full invalidation.
                    client.dirty = true;
                    continue;
                }
                if client.buf.starts_with(b"\x1b[<") {
                    match input::decode_key(&client.buf) {
                        Decoded::Key {
                            key: Key::Mouse(ev),
                            consumed,
                        } => {
                            client.buf.drain(..consumed);
                            client.wait_since = None;
                            if let Some(sid) = client_session_id(client) {
                                self.handle_mouse_event(client, sid, ev);
                            }
                            continue;
                        }
                        Decoded::Key { key: _, consumed } => {
                            let raw: Vec<u8> = client.buf.drain(..consumed).collect();
                            client.wait_since = None;
                            if let Some(sid) = client_session_id(client)
                                && self.write_active_pane(sid, &raw)
                            {
                                client.dirty = true;
                            }
                            continue;
                        }
                        Decoded::Incomplete => {
                            if client.wait_since.is_none() {
                                client.wait_since = Some(Instant::now());
                            }
                            break;
                        }
                    }
                } else if client.buf.starts_with(b"\x1b[M") {
                    if client.buf.len() < 6 {
                        if client.wait_since.is_none() {
                            client.wait_since = Some(Instant::now());
                        }
                        break;
                    }
                    let button = client.buf[3].saturating_sub(32);
                    let x = client.buf[4].saturating_sub(32) as u16;
                    let y = client.buf[5].saturating_sub(32) as u16;
                    let press = (button & 3) != 3;
                    client.buf.drain(..6);
                    client.wait_since = None;
                    let ev = input::MouseEvent {
                        button,
                        x,
                        y,
                        press,
                    };
                    if let Some(sid) = client_session_id(client) {
                        self.handle_mouse_event(client, sid, ev);
                    }
                    continue;
                } else {
                    // Defensive fallback so malformed input never stalls.
                    let byte = client.buf.remove(0);
                    if let Some(sid) = client_session_id(client)
                        && self.write_active_pane(sid, &[byte])
                    {
                        client.dirty = true;
                    }
                    continue;
                }
            }
        }
    }

    /// Sends input to the active pane and jumps its viewport back to the live
    /// bottom if it was scrolled into scrollback. Returns true if the scroll
    /// position changed.
    fn write_active_pane(&mut self, session_id: u64, bytes: &[u8]) -> bool {
        let Some(si) = self.session_index(session_id) else {
            return false;
        };
        let pane_id = {
            let s = &self.sessions[si];
            let Some(buffer) = s.buffers.get(s.active_buffer) else {
                return false;
            };
            buffer.active_pane
        };
        let mut scroll_reset = false;
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            scroll_reset = pane.reset_scroll();
            pane.pty.write(bytes);
        }
        if scroll_reset {
            self.mark_session_dirty(session_id);
        }
        scroll_reset
    }

    fn write_pane(&mut self, pane_id: PaneId, bytes: &[u8]) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.pty.write(bytes);
        }
    }

    fn scroll_active_pane(&mut self, session_id: u64, lines: isize) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let Some(pane_id) = self
            .sessions
            .get(si)
            .and_then(|s| s.buffers.get(s.active_buffer))
            .map(|b| b.active_pane)
        else {
            return;
        };
        let changed = self
            .panes
            .get_mut(&pane_id)
            .map(|p| p.scroll_by(lines))
            .unwrap_or(false);
        if changed {
            self.mark_session_dirty(session_id);
        }
    }

    fn scroll_active_pane_to_top(&mut self, session_id: u64) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let Some(pane_id) = self
            .sessions
            .get(si)
            .and_then(|s| s.buffers.get(s.active_buffer))
            .map(|b| b.active_pane)
        else {
            return;
        };
        let changed = self
            .panes
            .get_mut(&pane_id)
            .map(|p| p.scroll_top())
            .unwrap_or(false);
        if changed {
            self.mark_session_dirty(session_id);
        }
    }

    fn scroll_active_pane_to_bottom(&mut self, session_id: u64) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let Some(pane_id) = self
            .sessions
            .get(si)
            .and_then(|s| s.buffers.get(s.active_buffer))
            .map(|b| b.active_pane)
        else {
            return;
        };
        let changed = self
            .panes
            .get_mut(&pane_id)
            .map(|p| p.reset_scroll())
            .unwrap_or(false);
        if changed {
            self.mark_session_dirty(session_id);
        }
    }

    fn pane_at(&self, si: usize, x: u16, y: u16) -> Option<PaneId> {
        let session = self.sessions.get(si)?;
        let buffer = session.buffers.get(session.active_buffer)?;
        let area = pane_area(session);
        if buffer.zoomed {
            let inside = x >= area.x && x < area.x + area.w && y >= area.y && y < area.y + area.h;
            return inside.then_some(buffer.active_pane);
        }
        layout::collect(&buffer.tree, area)
            .panes
            .into_iter()
            .find(|(_, r)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
            .map(|(id, _)| id)
    }

    fn pane_rect(&self, si: usize, pane_id: PaneId) -> Option<Rect> {
        let session = self.sessions.get(si)?;
        let buffer = session.buffers.get(session.active_buffer)?;
        let area = pane_area(session);
        if buffer.zoomed {
            return (buffer.active_pane == pane_id).then_some(area);
        }
        layout::collect(&buffer.tree, area)
            .panes
            .into_iter()
            .find(|(id, _)| *id == pane_id)
            .map(|(_, r)| r)
    }

    fn focus_pane(&mut self, session_id: u64, pane_id: PaneId) -> bool {
        let Some(si) = self.session_index(session_id) else {
            return false;
        };
        let (changed, previous_pane) = {
            let session = &mut self.sessions[si];
            let Some(buffer) = session.buffers.get_mut(session.active_buffer) else {
                return false;
            };
            if buffer.active_pane == pane_id {
                (false, None)
            } else {
                let old = buffer.active_pane;
                buffer.active_pane = pane_id;
                (true, Some(old))
            }
        };
        if changed {
            if let Some(old) = previous_pane
                && let Some(pane) = self.panes.get_mut(&old)
                && pane.copy_mode.take().is_some()
            {
                pane.reset_scroll();
            }
            self.touch_pane(pane_id);
            self.mark_session_dirty(session_id);
        }
        changed
    }

    fn forward_mouse_to_pane(
        &mut self,
        si: usize,
        pane_id: PaneId,
        ev: input::MouseEvent,
        mode: vt100::MouseProtocolMode,
        enc: vt100::MouseProtocolEncoding,
    ) {
        let Some(rect) = self.pane_rect(si, pane_id) else {
            return;
        };
        let max_x = rect.w.max(1);
        let max_y = rect.h.max(1);
        let x = ev.x.saturating_sub(rect.x).clamp(1, max_x);
        let y = ev.y.saturating_sub(rect.y).clamp(1, max_y);
        if let Some(bytes) = encode_child_mouse(ev, mode, enc, x, y) {
            self.write_pane(pane_id, &bytes);
        }
    }

    fn active_copy_mode_pane(&self, session_id: u64) -> Option<PaneId> {
        let si = self.session_index(session_id)?;
        let buffer = self
            .sessions
            .get(si)?
            .buffers
            .get(self.sessions[si].active_buffer)?;
        self.panes
            .get(&buffer.active_pane)?
            .copy_mode
            .map(|_| buffer.active_pane)
    }

    fn clear_other_copy_modes(&mut self, keep: PaneId) {
        for (&pid, pane) in self.panes.iter_mut() {
            if pid != keep && pane.copy_mode.take().is_some() {
                pane.reset_scroll();
            }
        }
    }

    fn enter_copy_mode(&mut self, pane_id: PaneId) -> bool {
        self.clear_other_copy_modes(pane_id);
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.start_copy_mode();
            true
        } else {
            false
        }
    }

    fn exit_copy_mode_pane(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.copy_mode = None;
            pane.reset_scroll();
        }
    }

    fn copy_to_clipboard(&mut self, client: &mut Client, text: &str) {
        self.clipboard = text.to_string();
        let encoded = base64_encode(text.as_bytes());
        let sequence = format!("\x1b]52;c;{encoded}\x1b\\");
        let _ = protocol::write_frame(&mut client.stream, S_OUTPUT, sequence.as_bytes());
        self.toast(client, &format!("copied {} chars", text.chars().count()));
    }

    fn handle_copy_mode_key(&mut self, client: &mut Client, pane_id: PaneId, key: Key) {
        if matches!(key, Key::Ctrl(0x01)) {
            self.exit_copy_mode_pane(pane_id);
            client.mouse_drag_pane = None;
            client.prefix_pending = true;
            client.wait_since = None;
            client.dirty = true;
            if let Some(sid) = client_session_id(client) {
                self.mark_session_dirty(sid);
            }
            return;
        }
        let mut dirty = false;
        let mut moved = false;
        match key {
            Key::Esc | Key::Char('q') | Key::Ctrl(0x03) => {
                self.exit_copy_mode_pane(pane_id);
                client.mouse_drag_pane = None;
                dirty = true;
            }
            Key::Char(' ') => {
                if let Some(pane) = self.panes.get_mut(&pane_id)
                    && let Some(cm) = pane.copy_mode.as_mut()
                {
                    cm.anchor = if cm.anchor.is_some() {
                        None
                    } else {
                        Some((cm.cursor_line, cm.cursor_col))
                    };
                    cm.mouse_drag = false;
                    dirty = true;
                }
            }
            Key::Enter => {
                let text = self
                    .panes
                    .get_mut(&pane_id)
                    .and_then(|pane| pane.copy_selection_text())
                    .unwrap_or_default();
                if !text.is_empty() {
                    self.copy_to_clipboard(client, &text);
                }
                self.exit_copy_mode_pane(pane_id);
                client.mouse_drag_pane = None;
                dirty = true;
            }
            Key::Arrow(dir, _) => {
                let mv = match dir {
                    Direction::Left => CopyMove::Left,
                    Direction::Right => CopyMove::Right,
                    Direction::Up => CopyMove::Up(1),
                    Direction::Down => CopyMove::Down(1),
                };
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    moved = pane.copy_move(mv);
                }
            }
            Key::Char(c) => {
                let mv = match c {
                    'h' => Some(CopyMove::Left),
                    'l' => Some(CopyMove::Right),
                    'k' => Some(CopyMove::Up(1)),
                    'j' => Some(CopyMove::Down(1)),
                    _ => None,
                };
                if let Some(mv) = mv
                    && let Some(pane) = self.panes.get_mut(&pane_id)
                {
                    moved = pane.copy_move(mv);
                }
            }
            Key::PageUp | Key::PageDown => {
                let half = self
                    .panes
                    .get(&pane_id)
                    .map(|pane| ((pane.pty.rows as usize) / 2).max(1))
                    .unwrap_or(1);
                let mv = if matches!(key, Key::PageUp) {
                    CopyMove::Up(half)
                } else {
                    CopyMove::Down(half)
                };
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    moved = pane.copy_move(mv);
                }
            }
            Key::Home => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    moved = pane.copy_move(CopyMove::Home);
                }
            }
            Key::End => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    moved = pane.copy_move(CopyMove::End);
                }
            }
            _ => {}
        }
        if moved || dirty {
            if let Some(sid) = client_session_id(client) {
                self.mark_session_dirty(sid);
            }
            client.dirty = true;
        }
    }

    fn begin_mouse_selection(&mut self, si: usize, pane_id: PaneId, ev: input::MouseEvent) -> bool {
        let Some(rect) = self.pane_rect(si, pane_id) else {
            return false;
        };
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return false;
        };
        let doc_top = pane.doc_view_top();
        let row =
            ev.y.saturating_sub(1)
                .saturating_sub(rect.y)
                .min(rect.h.saturating_sub(1)) as usize;
        let col =
            ev.x.saturating_sub(1)
                .saturating_sub(rect.x)
                .min(rect.w.saturating_sub(1))
                .min(pane.pty.cols.saturating_sub(1));
        let total = pane.total_doc_lines().max(1);
        let line = (doc_top + row).min(total - 1);
        pane.copy_mode = Some(CopyModeState {
            cursor_line: line,
            cursor_col: col,
            anchor: Some((line, col)),
            mouse_drag: true,
        });
        true
    }

    fn update_mouse_selection(&mut self, si: usize, pane_id: PaneId, ev: input::MouseEvent) {
        let Some(rect) = self.pane_rect(si, pane_id) else {
            return;
        };
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let doc_top = pane.doc_view_top();
        let row =
            ev.y.saturating_sub(1)
                .saturating_sub(rect.y)
                .min(rect.h.saturating_sub(1)) as usize;
        let col =
            ev.x.saturating_sub(1)
                .saturating_sub(rect.x)
                .min(rect.w.saturating_sub(1))
                .min(pane.pty.cols.saturating_sub(1));
        let total = pane.total_doc_lines().max(1);
        let line = (doc_top + row).min(total - 1);
        if let Some(cm) = pane.copy_mode.as_mut() {
            cm.cursor_line = line;
            cm.cursor_col = col;
        }
    }

    fn finish_mouse_selection(&mut self, client: &mut Client, pane_id: PaneId) {
        let text = {
            let Some(pane) = self.panes.get_mut(&pane_id) else {
                return;
            };
            match pane.copy_mode {
                Some(cm) if cm.anchor != Some((cm.cursor_line, cm.cursor_col)) => {
                    pane.copy_selection_text().unwrap_or_default()
                }
                _ => String::new(),
            }
        };
        if !text.is_empty() {
            self.copy_to_clipboard(client, &text);
        }
        self.exit_copy_mode_pane(pane_id);
        client.mouse_drag_pane = None;
        if let Some(sid) = client_session_id(client) {
            self.mark_session_dirty(sid);
        }
        client.dirty = true;
    }

    fn handle_mouse_event(&mut self, client: &mut Client, session_id: u64, ev: input::MouseEvent) {
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let mx = ev.x.saturating_sub(1);
        let my = ev.y.saturating_sub(1);

        // A mouse drag selection keeps receiving motion/release events even if
        // the pointer leaves the pane.
        if let Some(drag_pane) = client.mouse_drag_pane {
            if ev.is_motion() {
                self.update_mouse_selection(si, drag_pane, ev);
                client.dirty = true;
                if let Some(sid) = client_session_id(client) {
                    self.mark_session_dirty(sid);
                }
                return;
            }
            if !ev.press && !ev.is_wheel() {
                self.finish_mouse_selection(client, drag_pane);
                return;
            }
        }

        let Some(pane_id) = self.pane_at(si, mx, my) else {
            return;
        };
        let active_pane = self
            .sessions
            .get(si)
            .and_then(|s| s.buffers.get(s.active_buffer))
            .map(|b| b.active_pane);
        let child_mouse = self.panes.get(&pane_id).and_then(|pane| {
            let screen = pane.parser.screen();
            let mode = screen.mouse_protocol_mode();
            if mode == vt100::MouseProtocolMode::None {
                None
            } else {
                Some((mode, screen.mouse_protocol_encoding()))
            }
        });

        if ev.is_wheel() {
            client.dirty = true;
            self.focus_pane(session_id, pane_id);
            if let Some((mode, enc)) = child_mouse {
                self.forward_mouse_to_pane(si, pane_id, ev, mode, enc);
            } else {
                let delta = if ev.is_wheel_up() {
                    WHEEL_SCROLL_LINES
                } else {
                    -WHEEL_SCROLL_LINES
                };
                let changed = self
                    .panes
                    .get_mut(&pane_id)
                    .map(|pane| {
                        if pane.copy_mode.is_some() {
                            let n = delta.unsigned_abs();
                            let mv = if delta > 0 {
                                CopyMove::Up(n)
                            } else {
                                CopyMove::Down(n)
                            };
                            pane.copy_move(mv)
                        } else {
                            pane.scroll_by(delta)
                        }
                    })
                    .unwrap_or(false);
                if changed {
                    self.mark_session_dirty(session_id);
                }
            }
            return;
        }
        if ev.is_motion() {
            if active_pane == Some(pane_id)
                && !client.suppress_mouse_release
                && let Some((mode, enc)) = child_mouse
            {
                self.forward_mouse_to_pane(si, pane_id, ev, mode, enc);
            }
            return;
        }
        if !ev.press {
            if client.suppress_mouse_release {
                client.suppress_mouse_release = false;
                return;
            }
            if active_pane == Some(pane_id)
                && let Some((mode, enc)) = child_mouse
            {
                self.forward_mouse_to_pane(si, pane_id, ev, mode, enc);
            }
            return;
        }

        // Button press (not wheel/motion).
        let is_left = (ev.button & (64 | 32)) == 0 && (ev.button & 3) == 0;
        if active_pane != Some(pane_id) {
            self.focus_pane(session_id, pane_id);
            client.dirty = true;
            if child_mouse.is_some() {
                client.suppress_mouse_release = true;
                return;
            }
        }
        if child_mouse.is_none() && is_left {
            if self.begin_mouse_selection(si, pane_id, ev) {
                client.mouse_drag_pane = Some(pane_id);
                client.dirty = true;
                if let Some(sid) = client_session_id(client) {
                    self.mark_session_dirty(sid);
                }
            }
            return;
        }
        client.suppress_mouse_release = false;
        if let Some((mode, enc)) = child_mouse {
            self.forward_mouse_to_pane(si, pane_id, ev, mode, enc);
        }
    }

    fn handle_key(&mut self, client: &mut Client, key: Key) {
        if client.overlay.is_active() {
            let overlay = std::mem::replace(&mut client.overlay, Overlay::None);
            match overlay {
                Overlay::Prompt(prompt) => self.handle_prompt_key(client, prompt, key),
                Overlay::Chooser { selected } => self.handle_chooser_key(client, selected, key),
                Overlay::BufferChooser { query, selected } => {
                    self.handle_buffer_chooser_key(client, query, selected, key)
                }
                Overlay::Help => {
                    // Any key closes help; overlay stays None.
                }
                Overlay::None => unreachable!(),
            }
            return;
        }
        if client.prefix_pending {
            client.prefix_pending = false;
            self.handle_prefix_key(client, key);
        }
    }

    fn handle_prompt_key(&mut self, client: &mut Client, mut prompt: Prompt, key: Key) {
        match prompt.kind {
            PromptKind::KillPane | PromptKind::KillBuffer => match key {
                Key::Char('y') | Key::Char('Y') => self.confirm_kill(client, prompt.kind),
                Key::Char('n') | Key::Char('N') | Key::Esc | Key::Ctrl(0x03) | Key::Enter => {}
                _ => client.overlay = Overlay::Prompt(prompt),
            },
            PromptKind::RenameBuffer | PromptKind::RenameSession => match key {
                Key::Char(c) => {
                    if !c.is_control() {
                        prompt.input.push(c);
                    }
                    client.overlay = Overlay::Prompt(prompt);
                }
                Key::Backspace => {
                    prompt.input.pop();
                    client.overlay = Overlay::Prompt(prompt);
                }
                Key::Ctrl(0x15) => {
                    prompt.input.clear();
                    client.overlay = Overlay::Prompt(prompt);
                }
                Key::Ctrl(0x03) | Key::Esc => {}
                Key::Enter => self.commit_rename(client, prompt),
                _ => client.overlay = Overlay::Prompt(prompt),
            },
        }
    }

    fn commit_rename(&mut self, client: &mut Client, prompt: Prompt) {
        let Some(session_id) = client_session_id(client) else {
            return;
        };
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        match prompt.kind {
            PromptKind::RenameBuffer => {
                let new_title = prompt.input.trim().to_string();
                if new_title.is_empty() {
                    self.toast(client, "buffer name cannot be empty");
                    return;
                }
                let active = self.sessions[si].active_buffer;
                let Some(buffer) = self.sessions[si].buffers.get_mut(active) else {
                    return;
                };
                buffer.title = new_title;
                self.recompute_layout(si);
                self.mark_session_redraw(session_id);
            }
            PromptKind::RenameSession => {
                let new_name = prompt.input.trim().to_string();
                if new_name.is_empty() {
                    self.toast(client, "session name cannot be empty");
                    return;
                }
                if new_name.chars().any(|c| c.is_control()) {
                    self.toast(client, "invalid session name");
                    return;
                }
                if self
                    .sessions
                    .iter()
                    .any(|s| s.id != session_id && s.name == new_name)
                {
                    self.toast(client, &format!("session already exists: {new_name}"));
                    return;
                }
                self.sessions[si].name = new_name;
                self.recompute_layout(si);
                self.mark_session_redraw(session_id);
            }
            _ => {}
        }
    }

    fn confirm_kill(&mut self, client: &mut Client, kind: PromptKind) {
        let Some(session_id) = client_session_id(client) else {
            return;
        };
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        match kind {
            PromptKind::KillPane => {
                let active = self.sessions[si].active_buffer;
                let Some(buffer) = self.sessions[si].buffers.get(active) else {
                    return;
                };
                let pid = buffer.active_pane;
                self.close_pane(pid, true);
            }
            PromptKind::KillBuffer => {
                let active = self.sessions[si].active_buffer;
                self.remove_buffer(si, active);
            }
            _ => {}
        }
    }

    fn handle_chooser_key(&mut self, client: &mut Client, selected: usize, key: Key) {
        let len = self.sessions.len();
        if len == 0 {
            return;
        }
        let selected = selected.min(len - 1);
        match key {
            Key::Arrow(Direction::Up, _) | Key::Char('k') => {
                let sel = if selected == 0 { len - 1 } else { selected - 1 };
                client.overlay = Overlay::Chooser { selected: sel };
            }
            Key::Arrow(Direction::Down, _) | Key::Char('j') => {
                let sel = (selected + 1) % len;
                client.overlay = Overlay::Chooser { selected: sel };
            }
            Key::Enter => {
                let target_id = self.sessions[selected].id;
                if client_session_id(client) != Some(target_id) {
                    self.switch_client_session(client, target_id);
                }
            }
            Key::Esc | Key::Char('q') | Key::Ctrl(0x03) => {}
            _ => client.overlay = Overlay::Chooser { selected },
        }
    }

    fn handle_buffer_chooser_key(
        &mut self,
        client: &mut Client,
        query: String,
        selected: usize,
        key: Key,
    ) {
        let Some(session_id) = client_session_id(client) else {
            return;
        };
        let Some(si) = self.session_index(session_id) else {
            return;
        };
        let titles: Vec<String> = self.sessions[si]
            .buffers
            .iter()
            .map(|b| b.title.clone())
            .collect();
        if titles.is_empty() {
            return;
        }
        let matches = fuzzy_filter(&query, &titles);
        let selected = if matches.is_empty() {
            0
        } else {
            selected.min(matches.len() - 1)
        };
        match key {
            Key::Arrow(Direction::Up, _) => {
                let sel = if matches.is_empty() {
                    0
                } else if selected == 0 {
                    matches.len() - 1
                } else {
                    selected - 1
                };
                client.overlay = Overlay::BufferChooser {
                    query,
                    selected: sel,
                };
            }
            Key::Arrow(Direction::Down, _) => {
                let sel = if matches.is_empty() {
                    0
                } else {
                    (selected + 1) % matches.len()
                };
                client.overlay = Overlay::BufferChooser {
                    query,
                    selected: sel,
                };
            }
            Key::Enter => {
                if let Some(&buffer_idx) = matches.get(selected) {
                    self.select_buffer_index(session_id, buffer_idx);
                } else {
                    client.overlay = Overlay::BufferChooser { query, selected };
                }
            }
            Key::Backspace => {
                let mut q = query;
                q.pop();
                client.overlay = Overlay::BufferChooser {
                    query: q,
                    selected: 0,
                };
            }
            Key::Ctrl(0x15) => {
                client.overlay = Overlay::BufferChooser {
                    query: String::new(),
                    selected: 0,
                };
            }
            Key::Esc | Key::Ctrl(0x03) => {}
            Key::Char(c) if !c.is_control() => {
                let mut q = query;
                q.push(c);
                client.overlay = Overlay::BufferChooser {
                    query: q,
                    selected: 0,
                };
            }
            _ => client.overlay = Overlay::BufferChooser { query, selected },
        }
    }

    fn new_session_from_client(&mut self, client: &mut Client) {
        let cwd = client_session_id(client).and_then(|sid| self.session_cwd(sid));
        let rows = client.rows;
        let cols = client.cols;
        match self.create_session(None, cwd.as_deref(), rows, cols) {
            Ok(new_id) => {
                let name = self
                    .sessions
                    .iter()
                    .find(|s| s.id == new_id)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                self.switch_client_session(client, new_id);
                client.overlay = Overlay::None;
                self.toast(client, &format!("new session: {name}"));
            }
            Err(e) => self.toast(client, &format!("could not create session: {e}")),
        }
    }

    fn detach_client(&mut self, client: &mut Client, session_id: u64) {
        let msg = match self.session_index(session_id) {
            Some(si) => format!("detached from session {}", self.sessions[si].name),
            None => "detached".to_string(),
        };
        let _ = protocol::write_frame(&mut client.stream, S_DETACHED, msg.as_bytes());
        let _ = client.stream.shutdown(Shutdown::Both);
        client.closing = true;
        client.prefix_pending = false;
    }

    fn handle_prefix_key(&mut self, client: &mut Client, key: Key) {
        let Some(session_id) = client_session_id(client) else {
            return;
        };
        match key {
            Key::Char('c') => {
                if let Err(e) = self.new_buffer(session_id) {
                    self.toast(client, &e);
                }
            }
            Key::Char('b') => {
                if let Some(si) = self.session_index(session_id) {
                    let len = self.sessions[si].buffers.len();
                    if len > 0 {
                        let selected = self.sessions[si].active_buffer.min(len - 1);
                        client.overlay = Overlay::BufferChooser {
                            query: String::new(),
                            selected,
                        };
                    }
                }
            }
            Key::Char(',') => {
                if let Some(si) = self.session_index(session_id)
                    && let Some(buffer) = self.sessions[si]
                        .buffers
                        .get(self.sessions[si].active_buffer)
                {
                    let input = buffer.title.clone();
                    client.overlay = Overlay::Prompt(Prompt {
                        kind: PromptKind::RenameBuffer,
                        input,
                    });
                }
            }
            Key::Char('n') => self.select_buffer_relative(session_id, 1),
            Key::Char('p') => self.select_buffer_relative(session_id, -1),
            Key::Char(c @ '1'..='9') => {
                let idx = (c as u8 - b'1') as usize;
                self.select_buffer_index(session_id, idx);
            }
            Key::Char('&') => {
                if let Some(si) = self.session_index(session_id)
                    && self.sessions[si]
                        .buffers
                        .get(self.sessions[si].active_buffer)
                        .is_some()
                {
                    client.overlay = Overlay::Prompt(Prompt {
                        kind: PromptKind::KillBuffer,
                        input: String::new(),
                    });
                }
            }
            Key::Char('%') => {
                if let Err(e) = self.split_active_pane(session_id, SplitDir::SideBySide) {
                    self.toast(client, &e);
                }
            }
            Key::Char('"') => {
                if let Err(e) = self.split_active_pane(session_id, SplitDir::Stacked) {
                    self.toast(client, &e);
                }
            }
            Key::Char('x') => {
                if let Some(si) = self.session_index(session_id)
                    && self.sessions[si]
                        .buffers
                        .get(self.sessions[si].active_buffer)
                        .is_some()
                {
                    client.overlay = Overlay::Prompt(Prompt {
                        kind: PromptKind::KillPane,
                        input: String::new(),
                    });
                }
            }
            Key::Char('z') => self.toggle_zoom(session_id),
            Key::Char('o') => self.focus_next_pane(session_id),
            Key::Char('s') => {
                let sel = self.session_index(session_id).unwrap_or(0);
                client.overlay = Overlay::Chooser { selected: sel };
            }
            Key::Char('C') => self.new_session_from_client(client),
            Key::Char('$') => {
                if let Some(si) = self.session_index(session_id) {
                    let input = self.sessions[si].name.clone();
                    client.overlay = Overlay::Prompt(Prompt {
                        kind: PromptKind::RenameSession,
                        input,
                    });
                }
            }
            Key::Char('d') => self.detach_client(client, session_id),
            Key::Char('?') => client.overlay = Overlay::Help,
            Key::Char('[') => {
                let pane_id = self
                    .session_index(session_id)
                    .and_then(|si| self.sessions.get(si))
                    .and_then(|s| s.buffers.get(s.active_buffer))
                    .map(|b| b.active_pane);
                if let Some(pane_id) = pane_id
                    && self.enter_copy_mode(pane_id)
                {
                    self.mark_session_dirty(session_id);
                    client.dirty = true;
                }
            }
            Key::Char(']') => {
                let data = self.clipboard.clone();
                if data.is_empty() {
                    self.toast(client, "clipboard is empty");
                } else {
                    let _ = self.write_active_pane(session_id, data.as_bytes());
                }
            }
            Key::Char('h') => self.focus_pane_direction(session_id, Direction::Left),
            Key::Char('j') => self.focus_pane_direction(session_id, Direction::Down),
            Key::Char('k') => self.focus_pane_direction(session_id, Direction::Up),
            Key::Char('l') => self.focus_pane_direction(session_id, Direction::Right),
            Key::Arrow(dir, mods) => {
                if mods.ctrl || mods.alt {
                    self.resize_active_pane(session_id, dir);
                    client.resize_mode = true;
                    client.resize_deadline = Some(Instant::now() + RESIZE_MODE_TIMEOUT);
                } else {
                    self.focus_pane_direction(session_id, dir);
                }
            }
            Key::PageUp => {
                let step = self
                    .session_index(session_id)
                    .map(|si| (pane_area(&self.sessions[si]).h / 2).max(1) as isize)
                    .unwrap_or(10);
                self.scroll_active_pane(session_id, step);
            }
            Key::PageDown => {
                let step = self
                    .session_index(session_id)
                    .map(|si| (pane_area(&self.sessions[si]).h / 2).max(1) as isize)
                    .unwrap_or(10);
                self.scroll_active_pane(session_id, -step);
            }
            Key::Home => self.scroll_active_pane_to_top(session_id),
            Key::End => self.scroll_active_pane_to_bottom(session_id),
            Key::Ctrl(0x01) => {
                let _ = self.write_active_pane(session_id, &[0x01]);
            }
            _ => {}
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        // Let the sticky resize window expire after an idle pause (i.e. when
        // the user has stopped holding Ctrl and tapping arrows).
        for client in self.clients.values_mut() {
            if client.resize_mode
                && client.buf.is_empty()
                && let Some(deadline) = client.resize_deadline
                && now >= deadline
            {
                client.resize_mode = false;
                client.resize_deadline = None;
            }
        }
        let timeout_ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| {
                if c.buf.first() == Some(&0x1b)
                    && let Some(since) = c.wait_since
                {
                    now.duration_since(since) >= Duration::from_millis(60)
                } else {
                    false
                }
            })
            .map(|(id, _)| *id)
            .collect();
        for id in timeout_ids {
            if let Some(mut client) = self.clients.remove(&id) {
                client.wait_since = None;
                let modal = client.prefix_pending || client.overlay.is_active();
                if modal {
                    if client.buf == [0x1b] {
                        client.buf.clear();
                        self.handle_key(&mut client, Key::Esc);
                    } else {
                        client.buf.clear();
                        client.prefix_pending = false;
                    }
                } else if client.resize_mode {
                    let raw = std::mem::take(&mut client.buf);
                    client.resize_mode = false;
                    client.resize_deadline = None;
                    // A partial/Esc sequence that timed out is passed through
                    // to the pane unchanged, just like any other key.
                    if let Some(sid) = client_session_id(&client) {
                        self.write_active_pane(sid, &raw);
                    }
                } else if let Some(copy_pane) =
                    client_session_id(&client).and_then(|sid| self.active_copy_mode_pane(sid))
                {
                    let raw = std::mem::take(&mut client.buf);
                    client.wait_since = None;
                    if raw == [0x1b] {
                        self.handle_copy_mode_key(&mut client, copy_pane, Key::Esc);
                    }
                } else {
                    // An incomplete mouse escape sequence in normal mode
                    // timed out; forward the raw bytes unchanged.
                    let raw = std::mem::take(&mut client.buf);
                    if let Some(sid) = client_session_id(&client) {
                        self.write_active_pane(sid, &raw);
                    }
                }
                client.dirty = true;
                if !client.closing
                    && let ClientKind::Attached { session_id } = client.kind
                    && self.session_index(session_id).is_none()
                {
                    let _ = protocol::write_frame(&mut client.stream, S_DETACHED, b"session ended");
                    client.closing = true;
                }
                if client.closing {
                    let _ = client.stream.shutdown(Shutdown::Both);
                } else {
                    self.clients.insert(id, client);
                }
            }
        }
        for client in self.clients.values_mut() {
            if let Some(t) = &client.toast
                && now >= t.expires_at
            {
                client.toast = None;
                client.dirty = true;
            }
        }
    }

    fn render_dirty(&mut self) {
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| c.dirty && matches!(c.kind, ClientKind::Attached { .. }))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(mut client) = self.clients.remove(&id) else {
                continue;
            };
            if client.closing {
                let _ = client.stream.shutdown(Shutdown::Both);
                continue;
            }
            let Some(session_id) = client_session_id(&client) else {
                self.clients.insert(id, client);
                continue;
            };
            let Some(si) = self.session_index(session_id) else {
                let _ = protocol::write_frame(&mut client.stream, S_DETACHED, b"session ended");
                let _ = client.stream.shutdown(Shutdown::Both);
                continue;
            };
            let (grid, cursor) = self.compose_grid(&client, si);
            let bytes = client.renderer.render(grid, cursor);
            client.dirty = false;
            if protocol::write_frame(&mut client.stream, S_OUTPUT, &bytes).is_err() {
                let _ = client.stream.shutdown(Shutdown::Both);
                continue;
            }
            self.clients.insert(id, client);
        }
    }

    fn compose_grid(&self, client: &Client, si: usize) -> (Grid, Option<Cursor>) {
        let session = &self.sessions[si];
        let rows = session.rows.max(1);
        let cols = session.cols.max(1);
        let mut grid = Grid::new(rows, cols);
        let outer = pane_area(session);

        // Active buffer panes fill the screen above the status bar.
        let mut pane_cursor: Option<Cursor> = None;
        let mut active_rect: Option<Rect> = None;
        if let Some(buffer) = session.buffers.get(session.active_buffer) {
            if buffer.zoomed {
                if let Some(pane) = self.panes.get(&buffer.active_pane) {
                    let rect = outer;
                    draw_pane(&mut grid, pane, rect);
                    if let Some(pos) = pane_cursor_in(pane, rect) {
                        pane_cursor = Some(pos);
                    }
                }
            } else {
                let layout = layout::collect(&buffer.tree, outer);
                for (pid, rect) in &layout.panes {
                    if let Some(pane) = self.panes.get(pid) {
                        draw_pane(&mut grid, pane, *rect);
                        if *pid == buffer.active_pane {
                            active_rect = Some(*rect);
                            if let Some(pos) = pane_cursor_in(pane, *rect) {
                                pane_cursor = Some(pos);
                            }
                        }
                    }
                }
                draw_borders(&mut grid, &layout, active_rect);
            }
        }

        // Status bar along the bottom row.
        if rows > 0 {
            let active_buffer = session.buffers.get(session.active_buffer);
            let copy_mode_active = active_buffer
                .and_then(|buffer| self.panes.get(&buffer.active_pane))
                .is_some_and(|pane| pane.copy_mode.is_some());
            let zoomed = active_buffer.is_some_and(|buffer| buffer.zoomed);
            draw_status_bar(
                &mut grid,
                rows - 1,
                session,
                client,
                copy_mode_active,
                zoomed,
            );
        }

        // Toast (hidden while a modal overlay is open).
        let mut cursor = pane_cursor;
        if !client.overlay.is_active()
            && let Some(t) = &client.toast
            && Instant::now() < t.expires_at
        {
            draw_toast(&mut grid, outer, &t.text);
        }

        match &client.overlay {
            Overlay::None => {}
            Overlay::Prompt(prompt) => {
                cursor = draw_prompt(&mut grid, outer, prompt, DIALOG_ON_WHITE)
                    .map(|(row, col)| Cursor::new(row, col));
            }
            Overlay::Chooser { selected } => {
                let names: Vec<String> = self
                    .sessions
                    .iter()
                    .map(|s| {
                        let buffer_word = if s.buffers.len() == 1 {
                            "buffer"
                        } else {
                            "buffers"
                        };
                        format!("{}  ({} {})", s.name, s.buffers.len(), buffer_word)
                    })
                    .collect();
                draw_chooser(
                    &mut grid,
                    outer,
                    "Sessions",
                    &names,
                    *selected,
                    "↑/↓ select · Enter switch · Esc cancel",
                    DIALOG_ON_WHITE,
                );
                cursor = None;
            }
            Overlay::BufferChooser { query, selected } => {
                let titles: Vec<String> = session.buffers.iter().map(|b| b.title.clone()).collect();
                let matches = fuzzy_filter(query, &titles);
                let selected = if matches.is_empty() {
                    0
                } else {
                    (*selected).min(matches.len() - 1)
                };
                let names: Vec<String> = matches
                    .iter()
                    .map(|&i| {
                        let mut label = format!("{}: {}", i + 1, session.buffers[i].title);
                        if i == session.active_buffer {
                            label.push_str("  (current)");
                        }
                        label
                    })
                    .collect();
                cursor = draw_buffer_chooser(&mut grid, outer, query, &names, selected, DIALOG_ON_WHITE)
                    .map(|(row, col)| Cursor::new(row, col));
            }
            Overlay::Help => {
                draw_help(&mut grid, outer, DIALOG_ON_WHITE);
                cursor = None;
            }
        }
        (grid, cursor)
    }
}

fn draw_status_bar(
    grid: &mut Grid,
    y: u16,
    session: &Session,
    client: &Client,
    copy_mode_active: bool,
    zoomed: bool,
) {
    let cols = grid.cols;
    if cols == 0 || y >= grid.rows {
        return;
    }
    let bg = C_STATUS_BG;
    let fill = Style::new(C_TEXT, bg);
    grid.fill_rect(0, y, cols, 1, fill);

    // Session name on the left.
    let name_style = Style::new(C_ACCENT, bg).bold();
    let max_name = (cols as usize).saturating_sub(10).max(4);
    let name = truncate_width(&session.name, max_name);
    let name_w = display_width(&name) as u16;
    let mut x = 1u16.min(cols);
    grid.put_str(x, y, cols.saturating_sub(x), &name, name_style);
    x = x.saturating_add(name_w).min(cols);

    // Active buffer label, separated from the session name by two spaces:
    // " main  2: editor".
    let mut content_end = x;
    if let Some(active) = session.buffers.get(session.active_buffer)
        && x + 2 < cols
    {
        let label_x = x + 2;
        let label = format!("{}: {}", session.active_buffer + 1, active.title);
        let avail = cols.saturating_sub(label_x);
        let clipped = truncate_width(&label, avail as usize);
        let pw = display_width(&clipped) as u16;
        if pw > 0 {
            grid.put_str(label_x, y, pw, &clipped, Style::new(C_WHITE, C_STATUS_BG));
            content_end = label_x + pw;
        }
    }

    // Right-aligned bright indicators for pending prefix, copy mode, and zoom.
    let mut indicators: Vec<(&str, &str)> = Vec::new();
    if client.prefix_pending {
        indicators.push(("^a …", "^a"));
    }
    if copy_mode_active {
        indicators.push(("COPY", "COPY"));
    }
    if zoomed {
        indicators.push(("ZOOM", "ZOOM"));
    }
    if !indicators.is_empty() {
        let hint_style = Style::new(C_WHITE, bg).bold();
        let format_badges = |badges: &[(&str, &str)], narrow: bool| {
            let labels: Vec<&str> = badges
                .iter()
                .map(|(full, short)| if narrow { *short } else { *full })
                .collect();
            format!(" {} ", labels.join("  "))
        };
        let mut candidates = vec![format_badges(&indicators, false)];
        if indicators.iter().any(|(full, short)| full != short) {
            candidates.push(format_badges(&indicators, true));
        }
        for (_, short) in &indicators {
            candidates.push(format!(" {short} "));
        }
        for candidate in candidates {
            let candidate_w = display_width(&candidate) as u16;
            if cols >= candidate_w {
                let hx = cols - candidate_w;
                if hx > content_end {
                    grid.put_str(hx, y, candidate_w, &candidate, hint_style);
                    break;
                }
            }
        }
    }
}

fn pane_cursor_in(pane: &Pane, rect: Rect) -> Option<Cursor> {
    if let Some(cm) = pane.copy_mode {
        let screen = pane.parser.screen();
        let view_top = screen.scrollback_len().saturating_sub(screen.scrollback());
        if cm.cursor_line >= view_top && cm.cursor_line < view_top + rect.h as usize {
            let row = (cm.cursor_line - view_top) as u16;
            let col = cm.cursor_col.min(rect.w.saturating_sub(1));
            return Some(Cursor::new(rect.y + row, rect.x + col));
        }
        return None;
    }
    let screen = pane.parser.screen();
    if screen.hide_cursor() || screen.scrollback() > 0 {
        return None;
    }
    let (cr, cc) = screen.cursor_position();
    if cr < rect.h && cc < rect.w {
        Some(Cursor::with_style(
            rect.y + cr,
            rect.x + cc,
            convert_cursor_style(screen.cursor_style()),
        ))
    } else {
        None
    }
}

fn convert_cursor_style(style: vt100::CursorStyle) -> CursorStyle {
    match style {
        vt100::CursorStyle::Default => CursorStyle::Default,
        vt100::CursorStyle::BlinkBlock => CursorStyle::BlinkBlock,
        vt100::CursorStyle::SteadyBlock => CursorStyle::SteadyBlock,
        vt100::CursorStyle::BlinkUnderline => CursorStyle::BlinkUnderline,
        vt100::CursorStyle::SteadyUnderline => CursorStyle::SteadyUnderline,
        vt100::CursorStyle::BlinkVerticalBar => CursorStyle::BlinkVerticalBar,
        vt100::CursorStyle::SteadyVerticalBar => CursorStyle::SteadyVerticalBar,
    }
}

fn convert_vt_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Default,
        vt100::Color::Idx(n) => Color::Idx(n),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn draw_pane(grid: &mut Grid, pane: &Pane, rect: Rect) {
    let screen = pane.parser.screen();
    let doc_top = screen.scrollback_len().saturating_sub(screen.scrollback());
    let selection = pane.copy_mode.and_then(|cm| {
        cm.anchor.map(|anchor| {
            let cursor = (cm.cursor_line, cm.cursor_col);
            if anchor <= cursor {
                (anchor, cursor)
            } else {
                (cursor, anchor)
            }
        })
    });
    let selection_style = Style::new(C_WHITE, C_BLACK);
    for r in 0..rect.h {
        let doc_line = doc_top + r as usize;
        for c in 0..rect.w {
            let mut cell = match screen.cell(r, c) {
                Some(cell) => {
                    let symbol = if cell.is_wide_continuation() {
                        Symbol::Continuation
                    } else {
                        let contents = cell.contents();
                        if contents.is_empty() || contents == " " {
                            Symbol::Blank
                        } else {
                            Symbol::from_text(contents)
                        }
                    };
                    let style = Style {
                        fg: convert_vt_color(cell.fgcolor()),
                        bg: convert_vt_color(cell.bgcolor()),
                        bold: cell.bold(),
                        dim: cell.dim(),
                        italic: cell.italic(),
                        underline: cell.underline(),
                        reverse: cell.inverse(),
                    };
                    Cell { symbol, style }
                }
                None => Cell::default(),
            };
            if let Some((start, end)) = selection {
                let selected = if doc_line < start.0 || doc_line > end.0 {
                    false
                } else if start.0 == end.0 {
                    c >= start.1 && c <= end.1
                } else if doc_line == start.0 {
                    c >= start.1
                } else if doc_line == end.0 {
                    c <= end.1
                } else {
                    true
                };
                if selected {
                    cell.style = selection_style;
                }
            }
            let x = rect.x + c;
            let y = rect.y + r;
            if x < grid.cols && y < grid.rows {
                grid.set_cell(x, y, cell);
            }
        }
    }
}

const BORDER_VERTICAL: u8 = 1;
const BORDER_HORIZONTAL: u8 = 2;

fn border_glyph(up: bool, down: bool, left: bool, right: bool, has_vertical: bool) -> &'static str {
    match (up, down, left, right) {
        (true, true, true, true) => "┼",
        (true, true, true, false) => "┤",
        (true, true, false, true) => "├",
        (true, false, true, true) => "┴",
        (false, true, true, true) => "┬",
        (true, false, false, true) => "└",
        (false, true, false, true) => "┌",
        (true, false, true, false) => "┘",
        (false, true, true, false) => "┐",
        (true, true, false, false) => "│",
        (true, false, false, false) => "│",
        (false, true, false, false) => "│",
        (false, false, true, true) => "─",
        (false, false, true, false) => "─",
        (false, false, false, true) => "─",
        (false, false, false, false) => {
            if has_vertical {
                "│"
            } else {
                "─"
            }
        }
    }
}

/// Draws the shared borders between panes, joined with proper box-drawing
/// junctions and without any outer frame (like tmux's `joined` borders).
///
/// Border cells use the terminal's default background. Inactive lines are
/// very light gray and active lines are bold black. With exactly two panes,
/// tmux's default `colour` indicator is used: only half of the shared border
/// takes the active style — top half for the left pane, bottom half for the
/// right pane (or left half for the top pane, right half for the bottom pane).
fn draw_borders(grid: &mut Grid, lay: &layout::Layout, active_rect: Option<Rect>) {
    if lay.separators.is_empty() {
        return;
    }
    let mut cells: HashMap<(u16, u16), u8> = HashMap::new();
    for sep in &lay.separators {
        match sep.dir {
            SplitDir::SideBySide => {
                for y in sep.y..(sep.y + sep.h) {
                    if sep.x < grid.cols && y < grid.rows {
                        *cells.entry((sep.x, y)).or_insert(0) |= BORDER_VERTICAL;
                    }
                }
            }
            SplitDir::Stacked => {
                for x in sep.x..(sep.x + sep.w) {
                    if x < grid.cols && sep.y < grid.rows {
                        *cells.entry((x, sep.y)).or_insert(0) |= BORDER_HORIZONTAL;
                    }
                }
            }
        }
    }
    if cells.is_empty() {
        return;
    }

    let normal = Style::new(C_INACTIVE_LINE, Color::Default);
    let active = Style::new(C_BLACK, Color::Default).bold();

    let two_pane = lay.panes.len() == 2 && lay.separators.len() == 1;
    let is_active_cell = |x: u16, y: u16| -> bool {
        if two_pane {
            let sep = &lay.separators[0];
            let Some(ar) = active_rect else {
                return false;
            };
            match sep.dir {
                SplitDir::SideBySide => {
                    let mid = sep.y + sep.h / 2;
                    if ar.x < sep.x { y <= mid } else { y > mid }
                }
                SplitDir::Stacked => {
                    let mid = sep.x + sep.w / 2;
                    if ar.y < sep.y { x <= mid } else { x > mid }
                }
            }
        } else if let Some(ar) = active_rect {
            // Border cells on the ring around the active pane, including the
            // junction cells at the ends of its sides (like tmux).
            let left = ar.x.saturating_sub(1);
            let right = ar.x + ar.w;
            let top = ar.y.saturating_sub(1);
            let bottom = ar.y + ar.h;
            ((x == left || x == right) && y >= top && y <= bottom)
                || ((y == top || y == bottom) && x >= left && x <= right)
        } else {
            false
        }
    };

    for (&(x, y), &flags) in &cells {
        let get = |nx: u16, ny: u16| -> u8 {
            if nx < grid.cols && ny < grid.rows {
                cells.get(&(nx, ny)).copied().unwrap_or(0)
            } else {
                0
            }
        };
        let up = y > 0 && {
            let n = get(x, y - 1);
            n != 0 && ((flags & BORDER_VERTICAL) != 0 || (n & BORDER_VERTICAL) != 0)
        };
        let down = {
            let n = if y + 1 < grid.rows { get(x, y + 1) } else { 0 };
            n != 0 && ((flags & BORDER_VERTICAL) != 0 || (n & BORDER_VERTICAL) != 0)
        };
        let left = x > 0 && {
            let n = get(x - 1, y);
            n != 0 && ((flags & BORDER_HORIZONTAL) != 0 || (n & BORDER_HORIZONTAL) != 0)
        };
        let right = {
            let n = if x + 1 < grid.cols { get(x + 1, y) } else { 0 };
            n != 0 && ((flags & BORDER_HORIZONTAL) != 0 || (n & BORDER_HORIZONTAL) != 0)
        };
        let glyph = border_glyph(up, down, left, right, (flags & BORDER_VERTICAL) != 0);
        let style = if is_active_cell(x, y) { active } else { normal };
        grid.set(x, y, glyph, style);
    }
}

fn centered_rect(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.w.max(1));
    let h = h.min(area.h.max(1));
    Rect::new(
        area.x + area.w.saturating_sub(w) / 2,
        area.y + area.h.saturating_sub(h) / 2,
        w,
        h,
    )
}

fn draw_toast(grid: &mut Grid, area: Rect, text: &str) {
    let max_w = area.w.saturating_sub(2);
    if max_w < 4 {
        return;
    }
    let label = truncate_width(&format!(" {text} "), max_w as usize);
    let w = display_width(&label) as u16;
    if w == 0 {
        return;
    }
    let x = area.x + area.w.saturating_sub(w + 1);
    let y = area.y + area.h.saturating_sub(2);
    let style = Style::new(C_TOAST_FG, C_TOAST_BG).bold();
    grid.put_str(x, y, w, &label, style);
}

fn draw_prompt(
    grid: &mut Grid,
    area: Rect,
    prompt: &Prompt,
    colors: DialogColors,
) -> Option<(u16, u16)> {
    if area.w < 4 || area.h < 2 {
        return None;
    }
    let popup_fill = Style::new(colors.fg, colors.bg);
    let border = Style::new(colors.border, colors.bg);
    let title_style = Style::new(colors.title, colors.bg).bold();
    let dim_style = Style::new(colors.dim, colors.bg);
    let text_style = Style::new(colors.fg, colors.bg);

    let (title, question, hint, input): (&str, &str, &str, Option<&str>) = match prompt.kind {
        PromptKind::RenameBuffer => ("Rename buffer", "", "", Some(prompt.input.as_str())),
        PromptKind::RenameSession => ("Rename session", "", "", Some(prompt.input.as_str())),
        PromptKind::KillPane => (
            "Kill pane",
            "Kill the active pane? [y/N]",
            "y confirm · n/Esc cancel",
            None,
        ),
        PromptKind::KillBuffer => (
            "Kill buffer",
            "Kill the active buffer? [y/N]",
            "y confirm · n/Esc cancel",
            None,
        ),
    };
    let content_w = display_width(question).max(display_width(hint)).max(22) as u16;
    let w = (content_w + 4).clamp(30, 52).min(area.w);
    // Rename prompts are compact input dialogs with no hint row below the
    // input; kill confirmations keep their y/N hint.
    let h = if input.is_some() { 3u16 } else { 4u16 }.min(area.h);
    if h < 3 {
        return None;
    }
    let rect = centered_rect(area, w, h);
    grid.draw_box(rect.x, rect.y, rect.w, rect.h, border, popup_fill);
    grid.box_title(rect.x, rect.y, rect.w, title, title_style);
    let inner_x = rect.x + 2;
    let inner_w = rect.w.saturating_sub(4);
    if let Some(input) = input {
        if inner_w >= 4 {
            grid.put_str(
                inner_x,
                rect.y + 1,
                2,
                "> ",
                Style::new(colors.title, colors.bg).bold(),
            );
            let field_x = inner_x + 2;
            let field_w = inner_w - 2;
            let max_text_w = (field_w as usize).saturating_sub(1);
            let mut visible = String::new();
            let mut vw = 0usize;
            for ch in input.chars().rev() {
                let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                if vw + cw > max_text_w {
                    break;
                }
                visible.insert(0, ch);
                vw += cw;
            }
            grid.put_str(field_x, rect.y + 1, field_w, &visible, text_style);
            let cursor_x = (field_x + vw as u16)
                .min(rect.x + rect.w.saturating_sub(2))
                .max(rect.x + 1);
            if rect.h >= 4 && inner_w > 0 {
                grid.put_str(
                    inner_x,
                    rect.y + 2,
                    inner_w,
                    &truncate_width(hint, inner_w as usize),
                    dim_style,
                );
            }
            return Some((rect.y + 1, cursor_x));
        }
        return None;
    }
    if inner_w > 0 {
        grid.put_str(
            inner_x,
            rect.y + 1,
            inner_w,
            &truncate_width(question, inner_w as usize),
            text_style,
        );
        if rect.h >= 4 {
            grid.put_str(
                inner_x,
                rect.y + 2,
                inner_w,
                &truncate_width(hint, inner_w as usize),
                dim_style,
            );
        }
    }
    None
}

fn draw_chooser(
    grid: &mut Grid,
    area: Rect,
    title: &str,
    names: &[String],
    selected: usize,
    hint: &str,
    colors: DialogColors,
) {
    if names.is_empty() || area.w < 8 || area.h < 4 {
        return;
    }
    let len = names.len();
    let selected = selected.min(len - 1);
    let popup_fill = Style::new(colors.fg, colors.bg);
    let border = Style::new(colors.border, colors.bg);
    let title_style = Style::new(colors.title, colors.bg).bold();
    let max_item = names.iter().map(|n| display_width(n)).max().unwrap_or(10);
    let desired_w = (max_item + 6)
        .max(display_width(title) + 6)
        .max(display_width(hint) + 4)
        .clamp(32, 56);
    let box_w = (desired_w as u16).min(area.w);
    let avail_items = area.h.saturating_sub(3) as usize;
    if avail_items == 0 {
        return;
    }
    let items_shown = len.min(avail_items);
    let box_h = (items_shown + 3) as u16;
    let rect = centered_rect(area, box_w, box_h);
    grid.draw_box(rect.x, rect.y, rect.w, rect.h, border, popup_fill);
    grid.box_title(rect.x, rect.y, rect.w, title, title_style);

    let scroll = if selected >= items_shown {
        (selected + 1 - items_shown).min(len - items_shown)
    } else {
        0
    };
    for vi in 0..items_shown {
        let idx = scroll + vi;
        if idx >= len {
            break;
        }
        let row_y = rect.y + 1 + vi as u16;
        let style = if idx == selected {
            Style::new(colors.sel_fg, colors.sel_bg).bold()
        } else {
            Style::new(colors.fg, colors.bg)
        };
        grid.fill_rect(rect.x + 1, row_y, rect.w.saturating_sub(2), 1, style);
        let clipped = truncate_width(&names[idx], (rect.w as usize).saturating_sub(4));
        grid.put_str(rect.x + 2, row_y, rect.w.saturating_sub(4), &clipped, style);
    }
    let hint_y = rect.y + 1 + items_shown as u16;
    let hint_style = Style::new(colors.dim, colors.bg);
    grid.put_str(
        rect.x + 2,
        hint_y,
        rect.w.saturating_sub(4),
        &truncate_width(hint, (rect.w as usize).saturating_sub(4)),
        hint_style,
    );
}

/// Case-insensitive fuzzy subsequence score. Higher is better; `None` means
/// the query is not a subsequence of the candidate.
fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let query_chars: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    let cand_chars: Vec<char> = candidate.chars().flat_map(|c| c.to_lowercase()).collect();
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut last_match: Option<usize> = None;
    let mut streak = 0i32;
    for (ci, &ch) in cand_chars.iter().enumerate() {
        if qi < query_chars.len() && ch == query_chars[qi] {
            score += 10;
            if let Some(last) = last_match {
                if ci == last + 1 {
                    streak += 1;
                    score += 15 * streak;
                } else {
                    streak = 0;
                    score -= (ci - last - 1).min(12) as i32;
                }
            } else if ci == 0
                || matches!(cand_chars[ci - 1], ' ' | '-' | '_' | ':' | '/' | '\\' | '.')
            {
                score += 20;
            }
            last_match = Some(ci);
            qi += 1;
            if qi == query_chars.len() {
                break;
            }
        }
    }
    if qi == query_chars.len() {
        score -= (cand_chars.len() as i32) / 4;
        Some(score)
    } else {
        None
    }
}

/// Returns indices of the best fuzzy matches for `query`, sorted by score
/// (ties keep original buffer order).
fn fuzzy_filter(query: &str, names: &[String]) -> Vec<usize> {
    if query.is_empty() {
        return (0..names.len()).collect();
    }
    // Match against the displayed "N: name" label so buffers can be picked by
    // number as well as fuzzy-matched by name. An exact buffer number gets a
    // strong bonus so it ranks first.
    let exact_number = query.trim().parse::<usize>().ok();
    let mut scored: Vec<(usize, i32)> = names
        .iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let label = format!("{}: {}", i + 1, name);
            let mut score = fuzzy_score(query, &label)?;
            if exact_number == Some(i + 1) {
                score += 10_000;
            }
            Some((i, score))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

fn draw_buffer_chooser(
    grid: &mut Grid,
    area: Rect,
    query: &str,
    names: &[String],
    selected: usize,
    colors: DialogColors,
) -> Option<(u16, u16)> {
    if area.w < 12 || area.h < 4 {
        return None;
    }
    let popup_fill = Style::new(colors.fg, colors.bg);
    let border = Style::new(colors.border, colors.bg);
    let title_style = Style::new(colors.title, colors.bg).bold();
    let dim_style = Style::new(colors.dim, colors.bg);
    let input_style = Style::new(colors.fg, colors.bg);
    let max_item = names.iter().map(|n| display_width(n)).max().unwrap_or(10);
    let title = "Buffers";
    let desired_w = (max_item + 6).max(display_width(title) + 6).clamp(36, 60);
    let box_w = (desired_w as u16).min(area.w);
    let avail_items = area.h.saturating_sub(3) as usize;
    if avail_items == 0 {
        return None;
    }
    let items_shown = names.len().min(avail_items);
    let box_h = if names.is_empty() {
        4u16
    } else {
        (items_shown + 3) as u16
    }
    .min(area.h.max(1));
    let rect = centered_rect(area, box_w, box_h);
    grid.draw_box(rect.x, rect.y, rect.w, rect.h, border, popup_fill);
    grid.box_title(rect.x, rect.y, rect.w, title, title_style);

    let inner_x = rect.x + 2;
    let inner_w = rect.w.saturating_sub(4);
    let query_y = rect.y + 1;
    if inner_w < 4 {
        return None;
    }
    grid.put_str(inner_x, query_y, 2, "> ", title_style);
    let field_x = inner_x + 2;
    let field_w = inner_w - 2;
    let max_q_w = (field_w as usize).saturating_sub(1);
    let mut visible = String::new();
    let mut vw = 0usize;
    for ch in query.chars().rev() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if vw + cw > max_q_w {
            break;
        }
        visible.insert(0, ch);
        vw += cw;
    }
    grid.put_str(field_x, query_y, field_w, &visible, input_style);
    let cursor_x = (field_x + vw as u16)
        .min(rect.x + rect.w.saturating_sub(2))
        .max(rect.x + 1);

    if names.is_empty() {
        let msg_y = rect.y + 2;
        if msg_y < rect.y + rect.h.saturating_sub(1) {
            grid.put_str(
                inner_x,
                msg_y,
                inner_w,
                &truncate_width("No matching buffers", inner_w as usize),
                dim_style,
            );
        }
    } else {
        let scroll = if selected >= items_shown {
            (selected + 1 - items_shown).min(names.len() - items_shown)
        } else {
            0
        };
        for vi in 0..items_shown {
            let idx = scroll + vi;
            if idx >= names.len() {
                break;
            }
            let row_y = rect.y + 2 + vi as u16;
            let style = if idx == selected {
                Style::new(colors.sel_fg, colors.sel_bg).bold()
            } else {
                Style::new(colors.fg, colors.bg)
            };
            grid.fill_rect(rect.x + 1, row_y, rect.w.saturating_sub(2), 1, style);
            let clipped = truncate_width(&names[idx], (rect.w as usize).saturating_sub(4));
            grid.put_str(rect.x + 2, row_y, rect.w.saturating_sub(4), &clipped, style);
        }
    }
    Some((query_y, cursor_x))
}

const HELP_LINES: &[(&str, &str)] = &[
    ("^a c", "new buffer"),
    ("^a b", "list / select buffer"),
    ("^a ,", "rename buffer"),
    ("^a n / p", "next / previous buffer"),
    ("^a 1-9", "select buffer"),
    ("^a &", "kill buffer"),
    ("^a %", "split pane left / right"),
    ("^a \"", "split pane top / bottom"),
    ("^a arrows / h j k l", "focus pane"),
    ("^a Ctrl+arrows", "resize pane (repeat Ctrl+arrows)"),
    ("^a PgUp / PgDn", "scroll pane (Home/End: top/bottom)"),
    ("^a [ / ]", "copy mode / paste copied text"),
    ("^a o", "next pane"),
    ("^a z", "zoom / unzoom pane"),
    ("^a x", "kill pane"),
    ("^a s", "switch session"),
    ("^a C", "new session"),
    ("^a $", "rename session"),
    ("^a d", "detach"),
    ("^a ^a", "send literal ^a"),
    ("^a ?", "this help"),
];

fn draw_help(grid: &mut Grid, area: Rect, colors: DialogColors) {
    if area.w < 12 || area.h < 4 {
        return;
    }
    let popup_fill = Style::new(colors.fg, colors.bg);
    let border = Style::new(colors.border, colors.bg);
    let title_style = Style::new(colors.title, colors.bg).bold();
    let key_style = Style::new(colors.title, colors.bg).bold();
    let desc_style = Style::new(colors.fg, colors.bg);
    let hint_style = Style::new(colors.dim, colors.bg);
    let key_col = 22usize;
    let desc_w = HELP_LINES
        .iter()
        .map(|(_, d)| display_width(d))
        .max()
        .unwrap_or(10);
    let desired_w = (key_col + 1 + desc_w + 4).clamp(44, 64);
    let box_w = (desired_w as u16).min(area.w);
    let total_lines = HELP_LINES.len();
    let (lines_shown, show_hint) = if area.h >= (total_lines + 3) as u16 {
        (total_lines, true)
    } else if area.h >= (total_lines + 2) as u16 {
        (total_lines, false)
    } else {
        (total_lines.min(area.h.saturating_sub(2) as usize), false)
    };
    if lines_shown == 0 {
        return;
    }
    let box_h = (lines_shown + if show_hint { 3 } else { 2 }) as u16;
    let rect = centered_rect(area, box_w, box_h);
    grid.draw_box(rect.x, rect.y, rect.w, rect.h, border, popup_fill);
    grid.box_title(rect.x, rect.y, rect.w, "Keybindings", title_style);
    let inner_x = rect.x + 2;
    let inner_w = rect.w.saturating_sub(4);
    for (i, (key, desc)) in HELP_LINES.iter().take(lines_shown).enumerate() {
        let row = rect.y + 1 + i as u16;
        if (key_col as u16) < inner_w {
            grid.put_str(inner_x, row, key_col as u16, key, key_style);
            grid.put_str(
                inner_x + key_col as u16,
                row,
                inner_w.saturating_sub(key_col as u16),
                &truncate_width(desc, inner_w.saturating_sub(key_col as u16) as usize),
                desc_style,
            );
        } else {
            grid.put_str(
                inner_x,
                row,
                inner_w,
                &truncate_width(&format!("{key} {desc}"), inner_w as usize),
                desc_style,
            );
        }
    }
    if show_hint {
        let hint_y = rect.y + 1 + lines_shown as u16;
        grid.put_str(
            inner_x,
            hint_y,
            inner_w,
            &truncate_width("Press any key to close", inner_w as usize),
            hint_style,
        );
    }
}

fn client_reader_thread(client_id: ClientId, mut stream: UnixStream, tx: Sender<Event>) {
    loop {
        match protocol::read_frame(&mut stream) {
            Ok(Some(frame)) => {
                if tx.send(Event::ClientFrame { client_id, frame }).is_err() {
                    break;
                }
            }
            Ok(None) => {
                let _ = tx.send(Event::ClientDisconnected { client_id });
                break;
            }
            Err(_) => {
                let _ = tx.send(Event::ClientDisconnected { client_id });
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn fuzzy_buffer_matching_and_sorting() {
        assert_eq!(fuzzy_score("", "anything"), Some(0));
        assert!(fuzzy_score("edt", "editor").is_some());
        assert!(fuzzy_score("EDT", "Editor").is_some());
        assert!(fuzzy_score("wrk", "work").is_some());
        assert!(fuzzy_score("zz", "editor").is_none());
        assert!(
            fuzzy_score("od", "work").is_none(),
            "letters must be in order"
        );

        let names: Vec<String> = ["editor", "work", "shell", "server"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(fuzzy_filter("", &names), vec![0, 1, 2, 3]);
        assert_eq!(fuzzy_filter("edt", &names), vec![0]);
        assert_eq!(fuzzy_filter("wrk", &names), vec![1]);
        assert!(fuzzy_filter("zz", &names).is_empty());
        // "se" matches shell and server; contiguous/word-start scoring keeps
        // both, sorted deterministically by score then original index.
        let se = fuzzy_filter("se", &names);
        assert_eq!(se.len(), 2);
        assert!(se.contains(&2) && se.contains(&3));

        // Prefix/contiguous match ranks ahead of a scattered subsequence.
        let names = vec!["xyztest".to_string(), "test".to_string()];
        assert_eq!(fuzzy_filter("test", &names), vec![1, 0]);

        // Buffers can be picked by number as well as by name.
        let names: Vec<String> = ["editor", "work", "shell"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(fuzzy_filter("1", &names), vec![0]);
        assert_eq!(fuzzy_filter("2", &names), vec![1]);
        assert_eq!(fuzzy_filter("3", &names), vec![2]);
        assert!(fuzzy_filter("10", &names).is_empty());
    }

    #[test]
    fn base64_encoding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"COPYME"), "Q09QWU1F");
        assert_eq!(base64_encode(b"DRAG"), "RFJBRw==");
    }

    #[test]
    fn border_glyphs_join_correctly() {
        assert_eq!(border_glyph(true, true, true, true, true), "┼");
        assert_eq!(border_glyph(true, true, true, false, true), "┤");
        assert_eq!(border_glyph(true, true, false, true, true), "├");
        assert_eq!(border_glyph(true, false, true, true, false), "┴");
        assert_eq!(border_glyph(false, true, true, true, false), "┬");
        assert_eq!(border_glyph(true, true, false, false, true), "│");
        assert_eq!(border_glyph(false, false, true, true, false), "─");
        assert_eq!(border_glyph(true, false, false, false, true), "│");
        assert_eq!(border_glyph(false, false, true, false, false), "─");
    }

    #[test]
    fn encode_child_mouse_events() {
        use vt100::MouseProtocolEncoding as Enc;
        use vt100::MouseProtocolMode as Mode;

        let press = input::MouseEvent {
            button: 0,
            x: 10,
            y: 5,
            press: true,
        };
        assert_eq!(
            encode_child_mouse(press, Mode::PressRelease, Enc::Sgr, 3, 4).unwrap(),
            b"\x1b[<0;3;4M"
        );
        let release = input::MouseEvent {
            button: 0,
            x: 10,
            y: 5,
            press: false,
        };
        assert!(encode_child_mouse(release, Mode::Press, Enc::Sgr, 3, 4).is_none());
        assert_eq!(
            encode_child_mouse(release, Mode::PressRelease, Enc::Sgr, 3, 4).unwrap(),
            b"\x1b[<0;3;4m"
        );
        assert_eq!(
            encode_child_mouse(release, Mode::PressRelease, Enc::Default, 3, 4).unwrap(),
            vec![0x1b, b'[', b'M', 3 + 32, 3 + 32, 4 + 32]
        );
        let wheel = input::MouseEvent {
            button: 64,
            x: 1,
            y: 1,
            press: true,
        };
        assert_eq!(
            encode_child_mouse(wheel, Mode::Press, Enc::Sgr, 1, 1).unwrap(),
            b"\x1b[<64;1;1M"
        );
        let motion = input::MouseEvent {
            button: 32,
            x: 1,
            y: 1,
            press: true,
        };
        assert!(encode_child_mouse(motion, Mode::PressRelease, Enc::Sgr, 1, 1).is_none());
        assert!(encode_child_mouse(motion, Mode::ButtonMotion, Enc::Sgr, 1, 1).is_some());
        assert!(encode_child_mouse(press, Mode::None, Enc::Sgr, 1, 1).is_none());
    }

    #[test]
    fn child_mouse_mode_detected_by_parser() {
        let (tx, _rx) = mpsc::channel();
        let colors = Arc::new(Mutex::new(TerminalColors::default_dark()));
        let mut parser = vt100::Parser::new_with_callbacks(
            nz(10),
            nz(20),
            0,
            PaneCallbacks { input: tx, colors },
        );
        assert_eq!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        );
        parser.process(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::PressRelease
        );
        assert_eq!(
            parser.screen().mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );
        parser.process(b"\x1b[?1000l");
        assert_eq!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        );
    }

    #[test]
    fn responds_to_common_terminal_queries() {
        let (tx, rx) = mpsc::channel();
        let colors = Arc::new(Mutex::new(TerminalColors::from_rgb(
            [0, 0, 0],
            [255, 255, 255],
        )));
        let mut parser = vt100::Parser::new_with_callbacks(
            nz(10),
            nz(20),
            0,
            PaneCallbacks {
                input: tx,
                colors: colors.clone(),
            },
        );
        parser.process(b"\x1b[6n");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[1;1R");
        parser.process(b"abc\x1b[6n");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[1;4R");
        parser.process(b"\x1b[5n");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[0n");
        parser.process(b"\x1b[c");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[?1;2c");
        parser.process(b"\x1b[>c");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[>0;0;0c");

        // Light terminal color queries (as used by OpenCode and others).
        parser.process(b"\x1b]10;?\x07");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b]10;rgb:0000/0000/0000\x1b\\");
        parser.process(b"\x1b]11;?\x1b\\");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\");
        parser.process(b"\x1b]11;rgb:1234/5678/9abc\x07");
        assert!(rx.try_recv().is_err(), "color set requests are not queries");
        parser.process(b"\x1b[?996n");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[?997;2n");

        // Switching to a dark terminal updates the replies.
        *colors.lock().unwrap() = TerminalColors::from_rgb([255, 255, 255], [0, 0, 0]);
        parser.process(b"\x1b]10;?\x07");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\");
        parser.process(b"\x1b]11;?\x07");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b]11;rgb:0000/0000/0000\x1b\\");
        parser.process(b"\x1b[?996n");
        assert_eq!(rx.try_recv().unwrap(), b"\x1b[?997;1n");

        // Unrelated sequences do not produce responses.
        parser.process(b"\x1b[2J");
        assert!(rx.try_recv().is_err());
    }
}
