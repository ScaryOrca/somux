mod client;
mod event;
mod grid;
mod input;
mod layout;
mod protocol;
mod pty;
mod server;

use std::path::PathBuf;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn socket_path() -> PathBuf {
    if let Ok(p) = std::env::var(pty::SOCKET_ENV)
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let uid = unsafe { libc::getuid() };
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("somux-{uid}")).join("somux.sock")
}

fn print_help() {
    println!(
        r#"somux {VERSION} — a small terminal multiplexer

USAGE:
  somux [new-session] [-s <name>]    Create a new session and attach (default)
  somux attach [-t <name>]           Attach to an existing session (most recent if omitted)
  somux ls                           List sessions
  somux kill-session -t <name>       Kill a session
  somux kill-server                  Kill the server and all sessions
  somux --help | --version

Buffers are hidden; the current buffer's name is shown in the bottom status
bar. Use Ctrl+a b to open the buffer list and pick another one.

PREFIX KEY: Ctrl+a (then the command key)

  ^a c          new buffer                   ^a %          split pane left/right
  ^a b          list / select buffer         ^a "          split pane top/bottom
  ^a ,          rename buffer                ^a arrows     focus pane (also h j k l)
  ^a n / p      next / previous buffer       ^a Ctrl+arrow resize pane
  ^a 1-9        select buffer                ^a o          next pane
  ^a &          kill buffer                  ^a z          zoom / unzoom pane
  ^a x          kill pane                    ^a s          switch session
  ^a C          new session                  ^a $          rename session
  ^a d          detach                       ^a ^a         send literal Ctrl+a
  ^a ?          show keybindings
"#
    );
}

fn parse_name_opt(args: &[String], flag: &str) -> Result<Option<String>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    if args.len() == 2 && args[0] == flag {
        return Ok(Some(args[1].clone()));
    }
    if args.len() == 1 {
        let arg = &args[0];
        if let Some(rest) = arg.strip_prefix(flag) {
            let rest = rest.strip_prefix('=').unwrap_or(rest);
            if !rest.is_empty() {
                return Ok(Some(rest.to_string()));
            }
        }
    }
    Err(format!("unexpected argument: {}", args[0]))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(args);
    std::process::exit(code);
}

fn run(args: Vec<String>) -> i32 {
    let socket = socket_path();
    if args.is_empty() {
        return client::cmd_attach(&socket, true, None);
    }
    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_help();
            0
        }
        "-V" | "--version" => {
            println!("somux {VERSION}");
            0
        }
        "__server" => match server::run_server() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("somux: server error: {e}");
                1
            }
        },
        "new-session" | "new" => match parse_name_opt(&args[1..], "-s") {
            Ok(name) => client::cmd_attach(&socket, true, name),
            Err(e) => {
                eprintln!("somux: {e}");
                eprintln!("usage: somux [new-session] [-s <name>]");
                2
            }
        },
        "attach" | "a" => match parse_name_opt(&args[1..], "-t") {
            Ok(name) => client::cmd_attach(&socket, false, name),
            Err(e) => {
                eprintln!("somux: {e}");
                eprintln!("usage: somux attach [-t <name>]");
                2
            }
        },
        "ls" | "list-sessions" => {
            if args.len() != 1 {
                eprintln!("somux: usage: somux ls");
                return 2;
            }
            client::cmd_list(&socket)
        }
        "kill-session" => {
            let rest = &args[1..];
            match parse_name_opt(rest, "-t") {
                Ok(Some(name)) => client::cmd_kill_session(&socket, &name),
                Ok(None) => {
                    eprintln!("somux: usage: somux kill-session -t <name>");
                    2
                }
                Err(e) => {
                    eprintln!("somux: {e}");
                    eprintln!("somux: usage: somux kill-session -t <name>");
                    2
                }
            }
        }
        "kill-server" => {
            if args.len() != 1 {
                eprintln!("somux: usage: somux kill-server");
                return 2;
            }
            client::cmd_kill_server(&socket)
        }
        s if s.starts_with('-') => match parse_name_opt(&args, "-s") {
            Ok(name) => client::cmd_attach(&socket, true, name),
            Err(e) => {
                eprintln!("somux: {e}");
                eprintln!("Run 'somux --help' for usage.");
                2
            }
        },
        other => {
            eprintln!("somux: unknown command: {other}");
            eprintln!("Run 'somux --help' for usage.");
            2
        }
    }
}
