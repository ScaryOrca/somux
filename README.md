# somux

[![Release](https://img.shields.io/github/v/release/ScaryOrca/somux)](https://github.com/ScaryOrca/somux/releases/latest)
[![Build and tests](https://img.shields.io/github/actions/workflow/status/ScaryOrca/somux/ci.yml?branch=main&label=build%20%26%20tests)](https://github.com/ScaryOrca/somux/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**somux** (ScaryOrca's multiplexer) is my take on a multiplexer. It's the only
multiplexer that works exactly how I want it to work. Customization options are
limited.

## Features

- Prefix key is **Ctrl+a**
- **Buffers are hidden** — Press **`Ctrl+a b`** to open a buffer list and pick
another one.

## Screenshots

![somux screenshot](assets/screenshot.png)

## Build and run

Requires a Rust toolchain (edition 2024, Rust 1.88+).

```sh
cargo build --release
./target/release/somux            # new session named after the hostname, attached
./target/release/somux new -s dev # new session named "dev"
```

Or install it into Cargo's bin directory:

```sh
cargo install --path .
somux
```

> In this environment Rust was installed via rustup into `~/.cargo/bin`; run
> `source ~/.cargo/env` (or add `~/.cargo/bin` to `PATH`) before using `cargo`.

## Command line

```
somux [new-session] [-s <name>]    Create a new session and attach (default)
somux attach [-t <name>]           Attach to a session (most recent if -t omitted)
somux ls                           List sessions (name, buffer count, attached clients)
somux kill-session -t <name>       Kill a session and its panes
somux kill-server                  Kill the server and all sessions
somux --help | --version
```

`somux` and `somux new` also accept the shorthand `somux -s <name>`.
Session names default to the machine's hostname; if that name is already in
use, `-1`, `-2`, … is appended (`hostname-1`, `hostname-2`, …).

The first client automatically starts a background server. Sessions keep
running when you detach, and can be reattached later. The server exits when its
last session ends (or on `somux kill-server`). Multiple clients can attach to
the same session; the session resizes to the terminal of whichever attached
client most recently sent input or resized its window, and falls back to the
most recently active remaining client when that client detaches.

The control socket lives at
`$XDG_RUNTIME_DIR/somux-<uid>/somux.sock` (or `/tmp/somux-<uid>/somux.sock`).
Set `SOMUX_SOCKET=/path/to.sock` to use a different socket (useful for tests or
for running isolated instances).

## Keybindings

All commands start with the prefix **Ctrl+a**.

| Key | Action |
| --- | --- |
| `^a c` | New buffer (hidden, becomes active) |
| `^a b` | Buffer chooser: list all buffers and select one |
| `^a ,` | Rename current buffer |
| `^a n` / `^a p` | Next / previous buffer |
| `^a 1` … `^a 9` | Select buffer by number |
| `^a &` | Kill current buffer (asks `y/N`) |
| `^a %` | Split active pane left / right |
| `^a "` | Split active pane top / bottom |
| `^a` + arrows, or `h j k l` | Focus pane in that direction |
| `^a` + `Ctrl`/`Alt` + arrows | Move a pane separator (resize; repeats stay active) |
| `^a o` | Focus next pane |
| `^a PgUp` / `^a PgDn` | Scroll active pane up / down half a page |
| `^a Home` / `^a End` | Jump to top of scrollback / back to live bottom |
| `^a [` | Enter copy mode (select/copy text) |
| `^a ]` | Paste copied text into the active pane |
| `^a z` | Zoom / unzoom active pane |
| `^a x` | Kill active pane (asks `y/N`) |
| `^a s` | Session chooser (`↑/↓` or `j/k`, Enter to switch, Esc to cancel) |
| `^a C` | Create a new session and switch to it |
| `^a $` | Rename session |
| `^a d` | Detach (session keeps running) |
| `^a ^a` | Send a literal Ctrl+a to the active pane |
| `^a ?` | Show keybindings overlay (any key closes) |

Inside the buffer chooser (`^a b`), type to fuzzy-filter buffers by name
(case-insensitive subsequence match, best matches sorted first). Matching runs
against each buffer's `N: name` label, so typing `1`, `2`, … also picks a
buffer by number. Use `↑`/`↓` to move through the matches, `Enter` to switch,
`Backspace` to edit the query (and `Ctrl+U` to clear it), or `Esc` to cancel.
`j`/`k` are ordinary query characters here (no vim navigation). The current
buffer is marked `(current)`; the selected row is shown by inverted colors with
no arrow marker, and there is no help text below the list.

While the prefix is pending the right side of the status bar shows a bright
white `^a …` indicator; in copy mode it shows `COPY`, and while the active
buffer is zoomed it shows `ZOOM`. These indicators can appear together (for
example `COPY  ZOOM`). A bare Esc cancels the pending prefix after ~60 ms.

Resizing is sticky while you keep holding `Ctrl`: after the first `^a` +
`Ctrl`/`Alt` + arrow, keep tapping `Ctrl`/`Alt` + arrows to resize further
without pressing the prefix again (holding the key for key-repeat also works).
Any other key (including Esc) ends resize mode and is delivered to the active
pane unchanged. Legacy terminal input doesn't report modifier-release events,
so resize mode also expires automatically after ~0.6 s with no resize key and
input returns to normal.

Typing, paste, Ctrl+C, Ctrl+Z, arrow keys, function keys, etc. are forwarded
raw to the active pane's PTY. New shells start in `$SHELL` (`/bin/bash` or
`/bin/sh` as fallback), named after the shell. Like tmux, new buffers,
splits, and sessions start in the session's original working directory
rather than following the active pane's current directory.

## Scrollback and mouse

- Each pane keeps up to 2000 lines of scrollback. Mouse wheel over a pane
  scrolls it 5 lines per notch and focuses that pane; `^a PgUp`/`^a PgDn` scroll
  the active pane by half a page, and `^a Home`/`^a End` jump to the top or back
  to the live bottom. The cursor is hidden while viewing scrollback; typing
  into the pane returns it to the live bottom.
- Left-clicking a pane focuses it. While attached, somux enables SGR
  mouse-event reporting (button-event tracking) on the outer terminal. Hold
  Shift to bypass somux and use your terminal's native text selection.
- If a program inside a pane enables xterm mouse reporting (for example vim,
  htop, or less), somux translates mouse press/release/wheel/motion events to
  that pane's local coordinates and the encoding it requested; otherwise mouse
  clicks/wheel control somux focus, scrollback, and text selection.

## Copy mode and text selection

- `^a [` enters copy mode on the active pane. The copy cursor starts at the
  live terminal cursor (or at the top of the current viewport if scrolled up).
  Move with arrows or `h j k l`, `PgUp`/`PgDn` for half pages, and `Home`/`End`
  for line start/end. The view follows the cursor through scrollback.
- `Space` starts a selection anchor at the copy cursor (press again to clear
  it). Moving the cursor extends the selection, which is highlighted inverted
  (white on black). `Enter` copies the selected text and leaves copy mode;
  `Esc` or `q` leaves copy mode without copying. `Ctrl+a` also exits copy mode
  and starts the prefix so you can switch buffers/panes.
- Mouse left-drag in a pane (when the pane's program hasn't enabled mouse
  reporting) selects text; releasing copies it and leaves selection. A plain
  click just focuses the pane. Wheel scrolling in copy mode moves the copy
  cursor/selection.
- Copied text is sent to the outer terminal's clipboard with OSC 52
  (`ESC ] 52 ; c ; <base64> ST`) and kept in somux's internal clipboard;
  `^a ]` pastes it into the active pane.

## Buffers and panes at a glance

- Buffers are hidden: there is no persistent tab list. The black bottom status
  bar shows the session name on the left (bold white) and the active buffer's
  white, non-bold `N: title` label (for example ` main  2: editor`). Normally
  the rest of the bar is empty; the right side shows bright white indicators
  when the prefix is pending (`^a …`), in copy mode (`COPY`), or zoomed
  (`ZOOM`), combining them when several apply.
- Pane area occupies the whole screen above the one-row status bar.
- Each buffer owns a binary split layout tree of panes. Panes are separated by
  shared border lines only (no outer frame around the layout), joined with
  proper box-drawing junctions like tmux's default `joined` borders. Border
  cells use no explicit background (the terminal's default background shows
  through): inactive lines are very light gray (`#cccccc`), active lines are
  bold black.
- With exactly two panes, somux copies tmux's default `pane-border-indicators
  colour` behavior: only half of the shared border is active-colored — the top
  half when the left pane is active / bottom half when the right pane is active
  (or the left half for the top pane / right half for the bottom pane). Zooming
  a pane temporarily hides the other panes and borders.
- All dialogs and popups (buffer picker, session chooser, rename/kill prompts,
  and help overlay) share the same colorscheme: white background with black
  text and border, dark gray hints, and an inverted selected row (black
  background with white text). Rename and kill prompts are compact dialogs
  with no separate hint line; kill confirmations show `[y/N]` in the question.
  Toasts are white with black text.
- Closing a pane collapses its split and focuses its sibling pane. Closing the
  last pane in a buffer closes the buffer; closing the last buffer ends the
  session and detaches its clients.
- Panes are full PTY-backed terminals emulated with the `vt100` crate. Common
  terminal queries (cursor position report `CSI 6n`, device status `CSI 5n`,
  primary/secondary device attributes) are answered so interactive programs
  don't hang waiting for replies. Cursor visibility and shape requests from
  the active pane (DECSCUSR: block, underline, or vertical bar, blinking or
  steady) are forwarded to the outer terminal.
- On attach the client asks the outer terminal for its default foreground and
  background colors (OSC 10 / OSC 11). Panes answer color-scheme queries from
  child programs (OSC 10/11/12, `CSI ?996n`) and shells receive a matching
  `COLORFGBG`, so theme-aware apps like OpenCode pick light or dark mode to
  match your terminal.

## Tests

```sh
cargo test
```

Unit tests cover protocol framing, layout math, key decoding, the grid/ANSI
renderer (verified by feeding rendered output into a `vt100` terminal emulator
and comparing cells/cursor), and terminal query responses.

Integration tests (`tests/integration.rs`) spawn the real binary inside PTYs
and emulate the client terminal with `vt100`, checking the actual rendered
screen for: the bottom status bar (session name + active buffer label) and
full-width pane output, hidden inactive buffers, the `^a b` buffer chooser
(fuzzy search, arrow keys, Enter, Esc cancel), buffer create/rename/switch/kill,
detach/reattach persistence, splits, directional focus, zoom, resize, pane
kill/focus cycling, session creation/rename/chooser, `ls`/`kill-session`/
`kill-server`, cwd inheritance, multiple clients, shell exit cleanup, literal
Ctrl+a forwarding, terminal resize, scrollback via mouse wheel and
PageUp/PageDown/Home/End, click-to-focus, mouse-event encoding, keyboard copy
mode selection, mouse drag selection, OSC 52 clipboard copy, and internal
paste.