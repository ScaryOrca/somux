//! Cell grid + ANSI diff renderer.
//!
//! The server composes a full screen as a grid of styled cells every time
//! something visible changes. `Renderer` turns that grid into a minimal ANSI
//! update compared to the previous frame and sends it to the client.

use std::fmt::Write as _;
use std::io::Write as _;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub const fn new(fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            reverse: false,
        }
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    #[cfg(test)]
    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    #[cfg(test)]
    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    #[cfg(test)]
    pub const fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorStyle {
    #[default]
    Default,
    BlinkBlock,
    SteadyBlock,
    BlinkUnderline,
    SteadyUnderline,
    BlinkVerticalBar,
    SteadyVerticalBar,
}

impl CursorStyle {
    fn decscusr(self) -> &'static [u8] {
        match self {
            Self::Default => b"\x1b[0 q",
            Self::BlinkBlock => b"\x1b[1 q",
            Self::SteadyBlock => b"\x1b[2 q",
            Self::BlinkUnderline => b"\x1b[3 q",
            Self::SteadyUnderline => b"\x1b[4 q",
            Self::BlinkVerticalBar => b"\x1b[5 q",
            Self::SteadyVerticalBar => b"\x1b[6 q",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub style: CursorStyle,
}

impl Cursor {
    pub const fn new(row: u16, col: u16) -> Self {
        Self {
            row,
            col,
            style: CursorStyle::Default,
        }
    }

    pub const fn with_style(row: u16, col: u16, style: CursorStyle) -> Self {
        Self { row, col, style }
    }
}

/// Compact cell content. Blank and single-character cells avoid heap
/// allocation; only multi-codepoint graphemes (e.g. combining marks) allocate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Symbol {
    #[default]
    Blank,
    /// Second half of a wide character.
    Continuation,
    Char(char),
    Text(Box<str>),
}

impl Symbol {
    /// Converts cell text from the terminal parser. An empty string means a
    /// wide-character continuation cell here.
    pub fn from_text(text: &str) -> Self {
        if text.is_empty() {
            return Symbol::Continuation;
        }
        if text == " " {
            return Symbol::Blank;
        }
        let mut chars = text.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Symbol::Char(c),
            _ => Symbol::Text(text.into()),
        }
    }

    pub fn is_continuation(&self) -> bool {
        matches!(self, Symbol::Continuation)
    }

    fn push_char(&mut self, ch: char) {
        match self {
            Symbol::Continuation => *self = Symbol::Char(ch),
            Symbol::Blank => {
                let mut s = String::from(" ");
                s.push(ch);
                *self = Symbol::Text(s.into_boxed_str());
            }
            Symbol::Char(c) => {
                let mut s = String::new();
                s.push(*c);
                s.push(ch);
                *self = Symbol::Text(s.into_boxed_str());
            }
            Symbol::Text(s) => {
                let mut n = String::with_capacity(s.len() + ch.len_utf8());
                n.push_str(s);
                n.push(ch);
                *s = n.into_boxed_str();
            }
        }
    }

    pub fn write_to(&self, out: &mut Vec<u8>) {
        match self {
            Symbol::Continuation => {}
            Symbol::Blank => out.push(b' '),
            Symbol::Char(c) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Symbol::Text(s) => out.extend_from_slice(s.as_bytes()),
        }
    }

    #[cfg(test)]
    fn to_text(&self) -> String {
        match self {
            Symbol::Blank => " ".to_string(),
            Symbol::Continuation => String::new(),
            Symbol::Char(c) => c.to_string(),
            Symbol::Text(s) => s.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub symbol: Symbol,
    pub style: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            symbol: Symbol::Blank,
            style: Style::default(),
        }
    }
}

impl Cell {
    pub fn blank(style: Style) -> Self {
        Self {
            symbol: Symbol::Blank,
            style,
        }
    }

    pub fn new(symbol: &str, style: Style) -> Self {
        Self {
            symbol: Symbol::from_text(symbol),
            style,
        }
    }
}

pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncates `s` to at most `max_w` terminal columns, adding an ellipsis when
/// content is cut off.
pub fn truncate_width(s: &str, max_w: usize) -> String {
    if UnicodeWidthStr::width(s) <= max_w {
        return s.to_string();
    }
    if max_w == 0 {
        return String::new();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > max_w - 1 {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    pub rows: u16,
    pub cols: u16,
    cells: Vec<Cell>,
}

impl Grid {
    pub fn new(rows: u16, cols: u16) -> Self {
        let n = rows as usize * cols as usize;
        Self {
            rows,
            cols,
            cells: vec![Cell::default(); n],
        }
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        if x < self.cols && y < self.rows {
            Some(y as usize * self.cols as usize + x as usize)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn cell(&self, x: u16, y: u16) -> Option<&Cell> {
        self.index(x, y).map(|i| &self.cells[i])
    }

    pub fn set_cell(&mut self, x: u16, y: u16, cell: Cell) {
        if let Some(i) = self.index(x, y) {
            self.cells[i] = cell;
        }
    }

    pub fn set(&mut self, x: u16, y: u16, symbol: &str, style: Style) {
        self.set_cell(x, y, Cell::new(symbol, style));
    }

    pub fn fill_rect(&mut self, x: u16, y: u16, w: u16, h: u16, style: Style) {
        let x1 = x.saturating_add(w).min(self.cols);
        let y1 = y.saturating_add(h).min(self.rows);
        for yy in y..y1 {
            for xx in x..x1 {
                self.set_cell(xx, yy, Cell::blank(style));
            }
        }
    }

    /// Writes text starting at (x, y), clipped to `max_w` columns.
    /// Returns the number of columns consumed.
    pub fn put_str(&mut self, x: u16, y: u16, max_w: u16, text: &str, style: Style) -> u16 {
        if y >= self.rows || x >= self.cols || max_w == 0 {
            return 0;
        }
        let limit = x.saturating_add(max_w).min(self.cols);
        let mut cur = x;
        let mut last_cell: Option<usize> = None;
        for ch in text.chars() {
            if cur >= limit {
                break;
            }
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cw == 0 {
                // Combining mark: append to the cell holding the base character.
                if let Some(i) = last_cell {
                    self.cells[i].symbol.push_char(ch);
                }
                continue;
            }
            if cur + cw as u16 > limit {
                break;
            }
            let symbol = if ch == ' ' {
                Symbol::Blank
            } else {
                Symbol::Char(ch)
            };
            self.set_cell(cur, y, Cell { symbol, style });
            last_cell = self.index(cur, y);
            if cw == 2 {
                self.set_cell(
                    cur + 1,
                    y,
                    Cell {
                        symbol: Symbol::Continuation,
                        style,
                    },
                );
            }
            cur += cw as u16;
        }
        cur - x
    }

    /// Draws a box over `rect` with filled interior. The border uses
    /// `border_style` (its background should match the fill background).
    pub fn draw_box(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        border_style: Style,
        fill_style: Style,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        self.fill_rect(x, y, w, h, fill_style);
        if w < 2 || h < 2 {
            return;
        }
        let x2 = x + w - 1;
        let y2 = y + h - 1;
        self.set(x, y, "┌", border_style);
        self.set(x2, y, "┐", border_style);
        self.set(x, y2, "└", border_style);
        self.set(x2, y2, "┘", border_style);
        for xx in (x + 1)..x2 {
            self.set(xx, y, "─", border_style);
            self.set(xx, y2, "─", border_style);
        }
        for yy in (y + 1)..y2 {
            self.set(x, yy, "│", border_style);
            self.set(x2, yy, "│", border_style);
        }
    }

    /// Draws a title embedded in the top border of a box: `┌─ title ───┐`.
    pub fn box_title(&mut self, x: u16, y: u16, w: u16, title: &str, style: Style) {
        if w < 4 {
            return;
        }
        let inner = (w - 4) as usize;
        let label = format!(" {} ", truncate_width(title, inner));
        let label_w = display_width(&label) as u16;
        // Overwrite the top border starting two cells in.
        let start = x + 2;
        let end = start.saturating_add(label_w).min(x + w - 1);
        self.put_str(start, y, end - start, &label, style);
        // Make sure the border continues with ─ up to the corner.
        for xx in end..(x + w - 1) {
            self.set(xx, y, "─", style);
        }
    }
}

fn emit_sgr(out: &mut Vec<u8>, style: &Style) {
    let mut s = String::from("\x1b[0");
    if style.bold {
        s.push_str(";1");
    }
    if style.dim {
        s.push_str(";2");
    }
    if style.italic {
        s.push_str(";3");
    }
    if style.underline {
        s.push_str(";4");
    }
    if style.reverse {
        s.push_str(";7");
    }
    match style.fg {
        Color::Default => {}
        Color::Idx(n) => {
            let _ = write!(s, ";38;5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";38;2;{r};{g};{b}");
        }
    }
    match style.bg {
        Color::Default => {}
        Color::Idx(n) => {
            let _ = write!(s, ";48;5;{n}");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(s, ";48;2;{r};{g};{b}");
        }
    }
    s.push('m');
    out.extend_from_slice(s.as_bytes());
}

pub struct Renderer {
    prev: Option<Grid>,
    cursor_style: CursorStyle,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            prev: None,
            cursor_style: CursorStyle::Default,
        }
    }

    /// Forces the next render to clear the terminal and redraw everything.
    pub fn invalidate(&mut self) {
        self.prev = None;
    }

    /// Renders `grid` as an ANSI update and returns the bytes to send to the
    /// client terminal. `cursor` is the desired visible cursor position and
    /// style, or `None` to hide it.
    ///
    /// Takes ownership of `grid` and keeps it as the previous frame for the
    /// next diff, avoiding a full deep clone on every render.
    pub fn render(&mut self, grid: Grid, cursor: Option<Cursor>) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        // Synchronized output (ignored by terminals that don't support it).
        out.extend_from_slice(b"\x1b[?2026h");
        out.extend_from_slice(b"\x1b[?25l");

        let blank;
        let full =
            !matches!(&self.prev, Some(prev) if prev.rows == grid.rows && prev.cols == grid.cols);
        let prev: &Grid = if full {
            out.extend_from_slice(b"\x1b[0m\x1b[2J\x1b[H");
            blank = Grid::new(grid.rows, grid.cols);
            &blank
        } else {
            self.prev.as_ref().unwrap()
        };

        let cols = grid.cols;
        let mut cur_style = Style::default();
        for row in 0..grid.rows {
            let row_start = row as usize * cols as usize;
            let row_cells = &grid.cells[row_start..row_start + cols as usize];
            let prev_cells = &prev.cells[row_start..row_start + cols as usize];
            let first = row_cells.iter().zip(prev_cells).position(|(a, b)| a != b);
            let Some(first) = first else { continue };
            let last = row_cells
                .iter()
                .zip(prev_cells)
                .rposition(|(a, b)| a != b)
                .unwrap_or(first);
            // Move cursor to the run start.
            let _ = write!(out, "\x1b[{};{}H", row + 1, first + 1);
            for cell in &row_cells[first..=last] {
                if cell.symbol.is_continuation() {
                    continue;
                }
                if cell.style != cur_style {
                    emit_sgr(&mut out, &cell.style);
                    cur_style = cell.style;
                }
                cell.symbol.write_to(&mut out);
            }
        }
        // Reset attributes before moving the cursor.
        out.extend_from_slice(b"\x1b[0m");
        if let Some(cursor) = cursor {
            let r = cursor.row.min(grid.rows.saturating_sub(1));
            let c = cursor.col.min(grid.cols.saturating_sub(1));
            if cursor.style != self.cursor_style {
                out.extend_from_slice(cursor.style.decscusr());
                self.cursor_style = cursor.style;
            }
            let _ = write!(out, "\x1b[{};{}H\x1b[?25h", r + 1, c + 1);
        }
        out.extend_from_slice(b"\x1b[?2026l");
        self.prev = Some(grid);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn nz(v: u16) -> NonZeroU16 {
        NonZeroU16::new(v).unwrap()
    }

    fn style_rgb(r: u8, g: u8, b: u8) -> Style {
        Style::new(Color::Rgb(r, g, b), Color::Default)
    }

    fn vt_style_to_ours(cell: &vt100::Cell) -> Style {
        Style {
            fg: vt_color(cell.fgcolor()),
            bg: vt_color(cell.bgcolor()),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            reverse: cell.inverse(),
        }
    }

    fn vt_color(c: vt100::Color) -> Color {
        match c {
            vt100::Color::Default => Color::Default,
            vt100::Color::Idx(n) => Color::Idx(n),
            vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
        }
    }

    fn assert_screen_matches(parser: &vt100::Parser, grid: &Grid) {
        let screen = parser.screen();
        for y in 0..grid.rows {
            for x in 0..grid.cols {
                let want = grid.cell(x, y).unwrap();
                let got = screen.cell(y, x).unwrap();
                if want.symbol.is_continuation() {
                    assert!(
                        got.is_wide_continuation(),
                        "cell ({x},{y}) should be wide continuation, got {:?}",
                        got.contents()
                    );
                    continue;
                }
                let got_text = if got.contents().is_empty() && !got.is_wide_continuation() {
                    " "
                } else {
                    got.contents()
                };
                assert_eq!(
                    got_text,
                    want.symbol.to_text(),
                    "text mismatch at ({x},{y})"
                );
                assert_eq!(
                    vt_style_to_ours(got),
                    want.style,
                    "style mismatch at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn render_full_frame_matches_grid() {
        let mut grid = Grid::new(4, 12);
        let s1 = Style::new(Color::Rgb(0x7a, 0xa2, 0xf7), Color::Rgb(0x1f, 0x23, 0x35)).bold();
        let s2 = Style::new(Color::Idx(196), Color::Idx(17));
        let s3 = Style::new(Color::Default, Color::Default)
            .underline()
            .italic();
        grid.put_str(0, 0, 12, "hello", s1);
        grid.put_str(0, 1, 12, "wörld", s2);
        grid.put_str(2, 2, 10, "漢字", s3);
        grid.set(
            11,
            3,
            "X",
            Style::new(Color::Rgb(1, 2, 3), Color::Default).reverse(),
        );

        let mut renderer = Renderer::new();
        let out = renderer.render(grid.clone(), Some(Cursor::new(2, 3)));
        let mut parser = vt100::Parser::new(nz(4), nz(12), 0);
        parser.process(&out);
        assert_screen_matches(&parser, &grid);
        assert_eq!(parser.screen().cursor_position(), (2, 3));
        assert!(!parser.screen().hide_cursor());
    }

    #[test]
    fn render_cursor_style() {
        let grid = Grid::new(3, 8);
        let mut renderer = Renderer::new();
        let mut parser = vt100::Parser::new(nz(3), nz(8), 0);

        let out = renderer.render(
            grid.clone(),
            Some(Cursor::with_style(1, 2, CursorStyle::SteadyVerticalBar)),
        );
        assert!(out.windows(5).any(|w| w == b"\x1b[6 q"));
        parser.process(&out);
        assert_eq!(
            parser.screen().cursor_style(),
            vt100::CursorStyle::SteadyVerticalBar
        );

        // Unchanged style is not re-emitted on the next frame.
        let out = renderer.render(
            grid.clone(),
            Some(Cursor::with_style(1, 2, CursorStyle::SteadyVerticalBar)),
        );
        assert!(!out.windows(5).any(|w| w == b"\x1b[6 q"));
        parser.process(&out);

        // Changing style emits the new DECSCUSR sequence.
        let out = renderer.render(
            grid.clone(),
            Some(Cursor::with_style(1, 2, CursorStyle::BlinkUnderline)),
        );
        assert!(out.windows(5).any(|w| w == b"\x1b[3 q"));
        parser.process(&out);
        assert_eq!(
            parser.screen().cursor_style(),
            vt100::CursorStyle::BlinkUnderline
        );

        // Hidden cursor leaves the style alone; reappearing resets it to default.
        let out = renderer.render(grid.clone(), None);
        parser.process(&out);
        assert!(parser.screen().hide_cursor());
        let out = renderer.render(grid.clone(), Some(Cursor::new(0, 0)));
        assert!(out.windows(5).any(|w| w == b"\x1b[0 q"));
        parser.process(&out);
        assert_eq!(parser.screen().cursor_style(), vt100::CursorStyle::Default);
    }

    #[test]
    fn render_diff_updates_changed_cells() {
        let mut grid = Grid::new(5, 20);
        let s1 = style_rgb(200, 100, 50);
        grid.put_str(0, 0, 20, "first line", s1);
        let mut renderer = Renderer::new();
        let mut parser = vt100::Parser::new(nz(5), nz(20), 0);
        let out1 = renderer.render(grid.clone(), Some(Cursor::new(0, 0)));
        parser.process(&out1);
        assert_screen_matches(&parser, &grid);

        // Change one cell in the middle, add text on another row, clear a cell.
        grid.set(4, 0, "Z", style_rgb(1, 2, 3));
        grid.put_str(0, 3, 20, "second", Style::default().bold());
        grid.set(0, 0, " ", Style::default());
        let out2 = renderer.render(grid.clone(), None);
        // Should not contain a full-screen clear.
        assert!(!out2.windows(4).any(|w| w == b"\x1b[2J"));
        parser.process(&out2);
        assert_screen_matches(&parser, &grid);
        assert!(parser.screen().hide_cursor());

        // Wide char replacement: narrow text -> wide glyph -> narrow text.
        grid.put_str(0, 1, 20, "漢a", Style::default());
        let out3 = renderer.render(grid.clone(), Some(Cursor::new(4, 19)));
        parser.process(&out3);
        assert_screen_matches(&parser, &grid);
        grid.put_str(0, 1, 20, "xyz", Style::default());
        let out4 = renderer.render(grid.clone(), Some(Cursor::new(4, 19)));
        parser.process(&out4);
        assert_screen_matches(&parser, &grid);
    }

    #[test]
    fn invalidate_forces_full_clear() {
        let grid = Grid::new(2, 5);
        let mut renderer = Renderer::new();
        let _ = renderer.render(grid.clone(), None);
        renderer.invalidate();
        let out = renderer.render(grid.clone(), None);
        assert!(out.windows(4).any(|w| w == b"\x1b[2J"));
        renderer.invalidate();
    }

    #[test]
    fn combining_marks_and_compact_symbols() {
        let mut grid = Grid::new(2, 8);
        grid.put_str(0, 0, 8, "e\u{0301}x", Style::default());
        assert_eq!(grid.cell(0, 0).unwrap().symbol.to_text(), "e\u{0301}");
        assert_eq!(grid.cell(1, 0).unwrap().symbol.to_text(), "x");
        grid.put_str(2, 0, 5, " ", Style::default());
        assert!(matches!(grid.cell(2, 0).unwrap().symbol, Symbol::Blank));

        let mut renderer = Renderer::new();
        let out = renderer.render(grid.clone(), None);
        let mut parser = vt100::Parser::new(nz(2), nz(8), 0);
        parser.process(&out);
        assert_screen_matches(&parser, &grid);
    }

    #[test]
    fn truncate_and_width() {
        assert_eq!(truncate_width("hello", 10), "hello");
        assert_eq!(truncate_width("hello", 5), "hello");
        assert_eq!(truncate_width("hello", 4), "hel…");
        assert_eq!(truncate_width("hello", 1), "…");
        assert_eq!(truncate_width("hello", 0), "");
        assert_eq!(display_width("漢a"), 3);
    }

    #[test]
    fn draw_box_and_title() {
        let mut grid = Grid::new(5, 20);
        let border = Style::new(Color::Idx(1), Color::Idx(2));
        let fill = Style::new(Color::Idx(3), Color::Idx(2));
        grid.draw_box(1, 1, 10, 3, border, fill);
        grid.box_title(1, 1, 10, "Hi", border);
        let row: String = (0..12)
            .map(|x| grid.cell(x, 1).unwrap().symbol.to_text())
            .collect();
        assert!(row.contains("Hi"), "{row:?}");
        assert_eq!(grid.cell(1, 1).unwrap().symbol.to_text(), "┌");
        assert_eq!(grid.cell(10, 1).unwrap().symbol.to_text(), "┐");
        assert_eq!(grid.cell(5, 2).unwrap().style.bg, fill.bg);
    }
}
