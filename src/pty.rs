//! PTY allocation, shell spawning, and reader/writer/waiter threads.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use crate::event::{Event, PaneId};

/// Environment variable used to let tests (or users) point somux at a custom
/// socket path.
pub const SOCKET_ENV: &str = "SOMUX_SOCKET";

pub struct Pty {
    pub pid: i32,
    master: OwnedFd,
    input_tx: Sender<Vec<u8>>,
    pub rows: u16,
    pub cols: u16,
}

fn set_cloexec(fd: RawFd) {
    unsafe {
        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

fn dup_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(new) })
    }
}

pub fn set_env_var(key: &str, value: &str) {
    if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) {
        unsafe {
            libc::setenv(k.as_ptr(), v.as_ptr(), 1);
        }
    }
}

pub fn default_shell() -> String {
    if let Ok(sh) = std::env::var("SHELL")
        && sh.starts_with('/')
        && Path::new(&sh).is_file()
    {
        return sh;
    }
    for candidate in ["/bin/bash", "/bin/sh"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

pub fn shell_title(shell: &str) -> String {
    Path::new(shell)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("shell")
        .to_string()
}

impl Pty {
    pub fn spawn(
        rows: u16,
        cols: u16,
        cwd: Option<&Path>,
        shell: &str,
        events: Sender<Event>,
        pane_id: PaneId,
    ) -> io::Result<Pty> {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        // Prepare everything that needs allocation before forking.
        let shell_c = CString::new(shell)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shell path"))?;
        let base = Path::new(shell)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(shell);
        let argv0 = CString::new(base)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shell name"))?;
        let cwd_c = match cwd {
            Some(p) => Some(
                CString::new(p.as_os_str().as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid cwd"))?,
            ),
            None => None,
        };
        let argv = [argv0.as_ptr(), std::ptr::null()];

        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let res = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        if res != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(master_fd);
        set_cloexec(slave_fd);

        let fork_res = unsafe { libc::fork() };
        if fork_res < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(err);
        }

        if fork_res == 0 {
            // Child: only async-signal-safe calls before exec.
            unsafe {
                libc::close(master_fd);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
                // The server ignores SIGHUP/SIGPIPE; restore defaults for the shell.
                for sig in [
                    libc::SIGPIPE,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGWINCH,
                    libc::SIGCHLD,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                if let Some(c) = &cwd_c {
                    libc::chdir(c.as_ptr());
                }
                libc::execv(shell_c.as_ptr(), argv.as_ptr());
                let msg = b"somux: failed to start shell\r\n";
                let _ = libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len());
                libc::_exit(127);
            }
        }

        // Parent
        unsafe {
            libc::close(slave_fd);
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let reader_fd = match dup_cloexec(master.as_raw_fd()) {
            Ok(fd) => fd,
            Err(e) => {
                unsafe {
                    libc::kill(fork_res, libc::SIGKILL);
                    let mut status = 0;
                    libc::waitpid(fork_res, &mut status, 0);
                }
                return Err(e);
            }
        };
        let writer_fd = match dup_cloexec(master.as_raw_fd()) {
            Ok(fd) => fd,
            Err(e) => {
                drop(reader_fd);
                unsafe {
                    libc::kill(fork_res, libc::SIGKILL);
                    let mut status = 0;
                    libc::waitpid(fork_res, &mut status, 0);
                }
                return Err(e);
            }
        };

        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();

        let ev_reader = events.clone();
        thread::spawn(move || pty_reader(pane_id, reader_fd, ev_reader));

        let ev_waiter = events;
        let pid = fork_res;
        thread::spawn(move || pty_waiter(pane_id, pid, ev_waiter));

        thread::spawn(move || pty_writer(writer_fd, input_rx));

        Ok(Pty {
            pid,
            master,
            input_tx,
            rows,
            cols,
        })
    }

    pub fn write(&self, data: &[u8]) {
        if !data.is_empty() {
            let _ = self.input_tx.send(data.to_vec());
        }
    }

    /// Returns a handle that can queue input for the pane's PTY.
    pub fn input_sender(&self) -> Sender<Vec<u8>> {
        self.input_tx.clone()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if rows == self.rows && cols == self.cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            let _ = libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
    }

    /// Terminates the child process group. The kernel delivers SIGHUP to the
    /// foreground process group when the PTY closes as well; this makes sure
    /// shells that ignore the terminal hangup still go away.
    pub fn terminate(&self) {
        let pid = self.pid;
        unsafe {
            libc::kill(-pid, libc::SIGHUP);
            libc::kill(-pid, libc::SIGTERM);
        }
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        });
    }
}

fn pty_reader(pane_id: PaneId, fd: OwnedFd, events: Sender<Event>) {
    let mut buf = [0u8; 16384];
    loop {
        let n = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n > 0 {
            let data = buf[..n as usize].to_vec();
            if events.send(Event::PtyOutput { pane_id, data }).is_err() {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // EIO on Linux means the slave side was closed.
            break;
        }
    }
    let _ = events.send(Event::PtyClosed { pane_id });
}

fn pty_writer(fd: OwnedFd, rx: mpsc::Receiver<Vec<u8>>) {
    while let Ok(data) = rx.recv() {
        let mut off = 0usize;
        while off < data.len() {
            let n = unsafe {
                libc::write(
                    fd.as_raw_fd(),
                    data[off..].as_ptr() as *const libc::c_void,
                    data.len() - off,
                )
            };
            if n > 0 {
                off += n as usize;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
        }
    }
}

fn pty_waiter(pane_id: PaneId, pid: i32, events: Sender<Event>) {
    let mut status = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
    let _ = events.send(Event::ChildExited { pane_id });
}

/// Reads the current working directory of a process from /proc.
pub fn process_cwd(pid: i32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}
