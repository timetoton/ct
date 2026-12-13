//! Terminal emulation core: grid, scrollback, escape sequence handling.
//!
//! Deliberately small: no reflow, no sixel, no ligatures. Just a solid
//! VT100/xterm subset that normal shells, editors, pagers and TUIs use.

use std::collections::VecDeque;

use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

/// Sentinel for "default foreground" in a cell's color slot.
pub const DEFAULT_FG: u32 = 0xFFFF_FFFE;
/// Sentinel for "default background" in a cell's color slot.
pub const DEFAULT_BG: u32 = 0xFFFF_FFFF;
/// Marker bit for direct (24-bit) colors. Palette indexes are 0..=255.
pub const DIRECT: u32 = 0x0100_0000;

const ATTR_BOLD: u8 = 1 << 0;
const ATTR_DIM: u8 = 1 << 1;
const ATTR_ITALIC: u8 = 1 << 2;
const ATTR_UNDERLINE: u8 = 1 << 3;
const ATTR_REVERSE: u8 = 1 << 4;
const ATTR_HIDDEN: u8 = 1 << 5;
const ATTR_STRIKE: u8 = 1 << 6;
const ATTR_WIDE_CONT: u8 = 1 << 7;

const MAX_OSC_CLIPBOARD: usize = 4 * 1024 * 1024;

/// A screen cell. Characters and attributes are packed into one u32 to keep
/// the struct at 12 bytes (scrollback is the dominant memory user).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub chattr: u32,
    pub fg: u32,
    pub bg: u32,
}

impl Cell {
    pub fn blank(bg: u32) -> Self {
        Self {
            chattr: b' ' as u32,
            fg: DEFAULT_FG,
            bg,
        }
    }

    fn new(ch: char, fg: u32, bg: u32, attr: u8) -> Self {
        Self {
            chattr: (ch as u32 & 0x00FF_FFFF) | ((attr as u32) << 24),
            fg,
            bg,
        }
    }

    pub fn ch(self) -> char {
        char::from_u32(self.chattr & 0x00FF_FFFF).unwrap_or(' ')
    }

    pub fn attr(self) -> u8 {
        (self.chattr >> 24) as u8
    }

    pub fn is_wide_cont(self) -> bool {
        self.attr() & ATTR_WIDE_CONT != 0
    }

    pub fn is_wide(self) -> bool {
        UnicodeWidthChar::width(self.ch()) == Some(2)
    }

    pub fn bold(self) -> bool {
        self.attr() & ATTR_BOLD != 0
    }
    pub fn dim(self) -> bool {
        self.attr() & ATTR_DIM != 0
    }
    pub fn italic(self) -> bool {
        self.attr() & ATTR_ITALIC != 0
    }
    pub fn underline(self) -> bool {
        self.attr() & ATTR_UNDERLINE != 0
    }
    pub fn reverse(self) -> bool {
        self.attr() & ATTR_REVERSE != 0
    }
    pub fn hidden(self) -> bool {
        self.attr() & ATTR_HIDDEN != 0
    }
    pub fn strike(self) -> bool {
        self.attr() & ATTR_STRIKE != 0
    }
}

#[derive(Clone)]
pub struct Row {
    pub cells: Vec<Cell>,
}

impl Row {
    fn blank(cols: usize) -> Self {
        Self {
            cells: vec![Cell::blank(DEFAULT_BG); cols],
        }
    }

    fn resize(&mut self, cols: usize) {
        self.cells.resize(cols, Cell::blank(DEFAULT_BG));
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut out = String::with_capacity(self.cells.len());
        for cell in &self.cells {
            if cell.is_wide_cont() {
                continue;
            }
            out.push(cell.ch());
        }
        out.trim_end().to_string()
    }
}

#[derive(Clone, Copy, Default)]
pub struct Modes {
    pub insert: bool,
    pub app_cursor: bool,
    pub origin: bool,
    pub wrap: bool,
    pub cursor_visible: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    /// 0 = off, 1 = press/release, 2 = button motion, 3 = any motion
    pub mouse_mode: u8,
    pub mouse_sgr: bool,
    pub alt_screen: bool,
}

#[derive(Clone, Copy)]
struct SavedCursor {
    x: usize,
    y: usize,
    fg: u32,
    bg: u32,
    attr: u8,
    wrap_pending: bool,
}

/// A text selection. Line numbers are absolute: scrollback lines first,
/// followed by the visible screen. Only normal (linear) selections for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor_line: usize,
    pub anchor_col: usize,
    pub head_line: usize,
    pub head_col: usize,
}

impl Selection {
    pub fn new(line: usize, col: usize) -> Self {
        Self {
            anchor_line: line,
            anchor_col: col,
            head_line: line,
            head_col: col,
        }
    }

    pub fn normalized(self) -> ((usize, usize), (usize, usize)) {
        let a = (self.anchor_line, self.anchor_col);
        let b = (self.head_line, self.head_col);
        if a <= b { (a, b) } else { (b, a) }
    }

    pub fn is_empty(self) -> bool {
        self.anchor_line == self.head_line && self.anchor_col == self.head_col
    }

    /// Inclusive column range selected on the given absolute line.
    pub fn cols_on(self, line: usize) -> Option<(usize, usize)> {
        let ((l0, c0), (l1, c1)) = self.normalized();
        if line < l0 || line > l1 {
            return None;
        }
        let start = if line == l0 { c0 } else { 0 };
        let end = if line == l1 { c1 } else { usize::MAX };
        Some((start, end))
    }
}

pub struct Terminal {
    pub cols: usize,
    pub rows: usize,
    screen: Vec<Row>,
    scrollback: VecDeque<Row>,
    max_scrollback: usize,
    /// Primary screen parked while the alternate screen is active.
    saved_primary: Option<Vec<Row>>,

    pub cursor_x: usize,
    pub cursor_y: usize,
    pen_fg: u32,
    pen_bg: u32,
    pen_attr: u8,
    saved_cursor: Option<SavedCursor>,

    scroll_top: usize,
    /// Exclusive bottom of the scroll region.
    scroll_bot: usize,
    wrap_pending: bool,
    tabs: Vec<bool>,
    last_char: char,

    pub modes: Modes,
    pub title: String,
    pub display_offset: usize,
    /// Bytes the emulator wants to send back to the pty (DA, DSR, ...).
    pub pending: Vec<u8>,
    /// Text an application asked us to put on the clipboard via OSC 52.
    pub clipboard_store: Option<String>,
    pub bell: bool,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            screen: vec![Row::blank(cols); rows],
            scrollback: VecDeque::new(),
            max_scrollback,
            saved_primary: None,
            cursor_x: 0,
            cursor_y: 0,
            pen_fg: DEFAULT_FG,
            pen_bg: DEFAULT_BG,
            pen_attr: 0,
            saved_cursor: None,
            scroll_top: 0,
            scroll_bot: rows,
            wrap_pending: false,
            tabs: default_tabs(cols),
            last_char: ' ',
            modes: Modes {
                wrap: true,
                cursor_visible: true,
                ..Default::default()
            },
            title: String::new(),
            display_offset: 0,
            pending: Vec::new(),
            clipboard_store: None,
            bell: false,
        }
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    pub fn alt_screen(&self) -> bool {
        self.modes.alt_screen
    }

    /// Absolute (scrollback-inclusive) line number of a viewport row.
    pub fn abs_line(&self, viewport_row: usize) -> usize {
        if self.modes.alt_screen {
            viewport_row
        } else {
            self.scrollback
                .len()
                .saturating_sub(self.display_offset)
                .saturating_add(viewport_row)
        }
    }

    pub fn visible_row(&self, y: usize) -> Option<&Row> {
        if y >= self.rows {
            return None;
        }
        if self.modes.alt_screen {
            return self.screen.get(y);
        }
        let base = self.scrollback.len().saturating_sub(self.display_offset);
        let idx = base + y;
        if idx < self.scrollback.len() {
            self.scrollback.get(idx)
        } else {
            self.screen.get(idx - self.scrollback.len())
        }
    }

    pub fn line_at(&self, abs: usize) -> Option<&Row> {
        if self.modes.alt_screen {
            return self.screen.get(abs);
        }
        if abs < self.scrollback.len() {
            self.scrollback.get(abs)
        } else {
            self.screen.get(abs - self.scrollback.len())
        }
    }

    pub fn scroll_display(&mut self, delta: isize) -> bool {
        if self.modes.alt_screen {
            return false;
        }
        let max = self.scrollback.len();
        let new = (self.display_offset as isize + delta).clamp(0, max as isize) as usize;
        if new == self.display_offset {
            return false;
        }
        self.display_offset = new;
        true
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        if self.display_offset != 0 {
            self.display_offset = 0;
            true
        } else {
            false
        }
    }

    pub fn set_display_offset(&mut self, offset: usize) -> bool {
        if self.modes.alt_screen {
            return false;
        }
        let offset = offset.min(self.scrollback.len());
        if offset == self.display_offset {
            return false;
        }
        self.display_offset = offset;
        true
    }

    pub fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    pub fn selection_text(&self, sel: Selection) -> String {
        if sel.is_empty() {
            return String::new();
        }
        let ((l0, _), (l1, _)) = sel.normalized();
        let mut lines = Vec::with_capacity(l1 - l0 + 1);
        for line in l0..=l1 {
            let Some(row) = self.line_at(line) else { break };
            let Some((start, end)) = sel.cols_on(line) else {
                continue;
            };
            let start = start.min(row.cells.len());
            let end = (end.saturating_add(1)).min(row.cells.len());
            let mut s = String::new();
            for cell in &row.cells[start..end] {
                if cell.is_wide_cont() {
                    continue;
                }
                s.push(cell.ch());
            }
            lines.push(s.trim_end().to_string());
        }
        lines.join("\n")
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }

        // Shrinking keeps the cursor visible. Rows above the cursor fall off
        // the top (into scrollback, as if they had scrolled away); if the
        // cursor is high up, the surplus is taken from the bottom instead so
        // top-anchored content is not lost.
        let old_rows = self.rows;
        if rows < old_rows {
            let delta = old_rows - rows;
            let from_top = delta.min(self.cursor_y);
            if from_top > 0 {
                if self.modes.alt_screen || self.max_scrollback == 0 {
                    self.screen.drain(0..from_top);
                } else {
                    for row in self.screen.drain(0..from_top) {
                        self.scrollback.push_back(row);
                    }
                    while self.scrollback.len() > self.max_scrollback {
                        self.scrollback.pop_front();
                    }
                    // Stay anchored on the same content if the user is
                    // inspecting scrollback.
                    if self.display_offset > 0 {
                        self.display_offset =
                            (self.display_offset + from_top).min(self.scrollback.len());
                    }
                }
                self.cursor_y -= from_top;
            }
            self.screen.truncate(rows);
        }

        self.cols = cols;
        self.rows = rows;
        resize_rows(&mut self.screen, cols, rows);
        if let Some(primary) = self.saved_primary.as_mut() {
            resize_rows(primary, cols, rows);
        }
        for row in self.scrollback.iter_mut() {
            row.resize(cols);
        }
        self.scroll_top = 0;
        self.scroll_bot = rows;
        self.tabs = default_tabs(cols);
        self.cursor_x = self.cursor_x.min(cols - 1);
        self.cursor_y = self.cursor_y.min(rows - 1);
        self.wrap_pending = false;
        self.display_offset = self.display_offset.min(self.scrollback.len());
    }

    /// Screen contents, for tests and debugging.
    #[cfg(test)]
    pub fn screen_text(&self) -> Vec<String> {
        self.screen.iter().map(Row::text).collect()
    }

    #[cfg(test)]
    pub fn scrollback_text(&self) -> Vec<String> {
        self.scrollback.iter().map(Row::text).collect()
    }

    // --- low level editing -------------------------------------------------

    fn blank_row(&self) -> Row {
        Row::blank(self.cols)
    }

    fn blank_screen(&self) -> Vec<Row> {
        vec![Row::blank(self.cols); self.rows]
    }

    fn linefeed(&mut self) {
        if self.cursor_y >= self.scroll_top && self.cursor_y + 1 >= self.scroll_bot {
            self.scroll_up(1);
        } else if self.cursor_y < self.rows - 1 {
            self.cursor_y += 1;
        }
        self.wrap_pending = false;
    }

    fn reverse_index(&mut self) {
        if self.cursor_y == self.scroll_top {
            self.scroll_down(1);
        } else if self.cursor_y > 0 {
            self.cursor_y -= 1;
        }
        self.wrap_pending = false;
    }

    fn scroll_up(&mut self, n: usize) {
        let top = self.scroll_top;
        let bot = self.scroll_bot.min(self.rows);
        if top >= bot {
            return;
        }
        for _ in 0..n.min(bot - top) {
            if top == 0 && bot == self.rows {
                let row = self.screen.remove(0);
                if !self.modes.alt_screen && self.max_scrollback > 0 {
                    self.scrollback.push_back(row);
                    while self.scrollback.len() > self.max_scrollback {
                        self.scrollback.pop_front();
                    }
                    // Keep the viewport anchored to the same content while
                    // the user is looking at scrollback.
                    if self.display_offset > 0 {
                        self.display_offset = (self.display_offset + 1).min(self.scrollback.len());
                    }
                }
                let blank = self.blank_row();
                self.screen.push(blank);
            } else {
                self.screen.remove(top);
                let blank = self.blank_row();
                self.screen.insert(bot - 1, blank);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let top = self.scroll_top;
        let bot = self.scroll_bot.min(self.rows);
        if top >= bot {
            return;
        }
        for _ in 0..n.min(bot - top) {
            self.screen.remove(bot - 1);
            let blank = self.blank_row();
            self.screen.insert(top, blank);
        }
    }

    fn clear_wide_at(&mut self, y: usize, x: usize) {
        let bg = self.pen_bg;
        if y >= self.screen.len() || x >= self.cols {
            return;
        }
        let row = &mut self.screen[y];
        if row.cells[x].is_wide_cont() && x > 0 {
            row.cells[x - 1] = Cell::blank(bg);
        }
        if row.cells[x].is_wide() && x + 1 < row.cells.len() {
            row.cells[x + 1] = Cell::blank(bg);
        }
    }

    fn insert_cells(&mut self, y: usize, x: usize, n: usize) {
        if x >= self.cols {
            return;
        }
        let n = n.min(self.cols - x).max(1);
        let bg = self.pen_bg;
        let row = &mut self.screen[y];
        for _ in 0..n {
            row.cells.insert(x, Cell::blank(bg));
        }
        row.cells.truncate(self.cols);
    }

    fn delete_cells(&mut self, y: usize, x: usize, n: usize) {
        if x >= self.cols {
            return;
        }
        let n = n.min(self.cols - x).max(1);
        let bg = self.pen_bg;
        let row = &mut self.screen[y];
        for _ in 0..n {
            if x < row.cells.len() {
                row.cells.remove(x);
            }
        }
        row.cells.resize(self.cols, Cell::blank(bg));
    }

    fn erase_cells(&mut self, y: usize, x: usize, n: usize) {
        if y >= self.rows || x >= self.cols {
            return;
        }
        let end = (x + n).min(self.cols);
        let bg = self.pen_bg;
        let row = &mut self.screen[y];
        for cell in &mut row.cells[x..end] {
            *cell = Cell::blank(bg);
        }
    }

    fn erase_line(&mut self, y: usize, mode: usize) {
        if y >= self.rows {
            return;
        }
        let (start, end) = match mode {
            0 => (self.cursor_x.min(self.cols - 1), self.cols),
            1 => (0, (self.cursor_x + 1).min(self.cols)),
            2 => (0, self.cols),
            _ => return,
        };
        self.erase_range(y, start, end);
        self.wrap_pending = false;
    }

    fn erase_range(&mut self, y: usize, start: usize, end: usize) {
        let bg = self.pen_bg;
        let row = &mut self.screen[y];
        for cell in &mut row.cells[start.min(self.cols)..end.min(self.cols)] {
            *cell = Cell::blank(bg);
        }
        // Don't leave half of a wide character behind.
        if start > 0 && row.cells[start - 1].is_wide() {
            row.cells[start - 1] = Cell::blank(bg);
        }
        if end < self.cols && row.cells[end].is_wide_cont() {
            row.cells[end] = Cell::blank(bg);
        }
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.erase_line(self.cursor_y, 0);
                for y in self.cursor_y + 1..self.rows {
                    self.erase_line(y, 2);
                }
            }
            1 => {
                self.erase_line(self.cursor_y, 1);
                for y in 0..self.cursor_y {
                    self.erase_line(y, 2);
                }
            }
            2 => {
                for y in 0..self.rows {
                    self.erase_line(y, 2);
                }
            }
            3 => {
                self.scrollback.clear();
                for y in 0..self.rows {
                    self.erase_line(y, 2);
                }
                self.display_offset = 0;
            }
            _ => {}
        }
        self.wrap_pending = false;
    }

    fn move_up(&mut self, n: usize) {
        let top = if self.cursor_y >= self.scroll_top {
            self.scroll_top
        } else {
            0
        };
        self.cursor_y = self.cursor_y.saturating_sub(n).max(top);
        self.wrap_pending = false;
    }

    fn move_down(&mut self, n: usize) {
        let bot = if self.cursor_y < self.scroll_bot {
            self.scroll_bot
        } else {
            self.rows
        };
        self.cursor_y = (self.cursor_y + n).min(bot.saturating_sub(1));
        self.wrap_pending = false;
    }

    fn insert_lines(&mut self, n: usize) {
        if self.cursor_y < self.scroll_top || self.cursor_y >= self.scroll_bot {
            return;
        }
        let n = n.min(self.scroll_bot - self.cursor_y).max(1);
        for _ in 0..n {
            self.screen.remove(self.scroll_bot - 1);
            let blank = self.blank_row();
            self.screen.insert(self.cursor_y, blank);
        }
        self.wrap_pending = false;
    }

    fn delete_lines(&mut self, n: usize) {
        if self.cursor_y < self.scroll_top || self.cursor_y >= self.scroll_bot {
            return;
        }
        let n = n.min(self.scroll_bot - self.cursor_y).max(1);
        for _ in 0..n {
            self.screen.remove(self.cursor_y);
            let blank = self.blank_row();
            self.screen.insert(self.scroll_bot - 1, blank);
        }
        self.wrap_pending = false;
    }

    fn set_alt_screen(&mut self, on: bool) {
        if on {
            if self.modes.alt_screen {
                return;
            }
            self.saved_cursor = Some(self.save_cursor());
            let alt = self.blank_screen();
            let primary = std::mem::replace(&mut self.screen, alt);
            self.saved_primary = Some(primary);
            self.modes.alt_screen = true;
            self.cursor_x = 0;
            self.cursor_y = 0;
            self.scroll_top = 0;
            self.scroll_bot = self.rows;
            self.wrap_pending = false;
            self.display_offset = 0;
        } else {
            if !self.modes.alt_screen {
                return;
            }
            if let Some(primary) = self.saved_primary.take() {
                self.screen = primary;
            }
            self.modes.alt_screen = false;
            if let Some(sc) = self.saved_cursor.take() {
                self.restore_cursor(sc);
            }
            self.scroll_top = 0;
            self.scroll_bot = self.rows;
            self.display_offset = 0;
        }
    }

    fn save_cursor(&self) -> SavedCursor {
        SavedCursor {
            x: self.cursor_x,
            y: self.cursor_y,
            fg: self.pen_fg,
            bg: self.pen_bg,
            attr: self.pen_attr,
            wrap_pending: self.wrap_pending,
        }
    }

    fn restore_cursor(&mut self, sc: SavedCursor) {
        self.cursor_x = sc.x.min(self.cols - 1);
        self.cursor_y = sc.y.min(self.rows - 1);
        self.pen_fg = sc.fg;
        self.pen_bg = sc.bg;
        self.pen_attr = sc.attr;
        self.wrap_pending = sc.wrap_pending;
    }

    fn reset_pen(&mut self) {
        self.pen_fg = DEFAULT_FG;
        self.pen_bg = DEFAULT_BG;
        self.pen_attr = 0;
    }

    fn hard_reset(&mut self) {
        self.screen = self.blank_screen();
        self.scrollback.clear();
        self.saved_primary = None;
        self.saved_cursor = None;
        self.modes = Modes {
            wrap: true,
            cursor_visible: true,
            ..Default::default()
        };
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.scroll_top = 0;
        self.scroll_bot = self.rows;
        self.wrap_pending = false;
        self.display_offset = 0;
        self.reset_pen();
        self.tabs = default_tabs(self.cols);
    }

    fn soft_reset(&mut self) {
        self.modes.insert = false;
        self.modes.app_cursor = false;
        self.modes.origin = false;
        self.modes.wrap = true;
        self.modes.cursor_visible = true;
        self.scroll_top = 0;
        self.scroll_bot = self.rows;
        self.wrap_pending = false;
        self.saved_cursor = None;
        self.reset_pen();
    }

    fn set_mode(&mut self, mode: u16, on: bool, private: bool) {
        if !private {
            if mode == 4 {
                self.modes.insert = on;
            }
            return;
        }
        match mode {
            1 => self.modes.app_cursor = on,
            6 => {
                self.modes.origin = on;
                self.cursor_x = 0;
                self.cursor_y = if on { self.scroll_top } else { 0 };
            }
            7 => self.modes.wrap = on,
            25 => self.modes.cursor_visible = on,
            47 | 1047 | 1049 => self.set_alt_screen(on),
            1048 => {
                if on {
                    self.csi_save();
                } else {
                    self.csi_restore();
                }
            }
            1000 => self.modes.mouse_mode = if on { 1 } else { 0 },
            1002 => self.modes.mouse_mode = if on { 2 } else { 0 },
            1003 => self.modes.mouse_mode = if on { 3 } else { 0 },
            1004 => self.modes.focus_events = on,
            1006 => self.modes.mouse_sgr = on,
            2004 => self.modes.bracketed_paste = on,
            _ => {}
        }
    }

    fn sgr(&mut self, vals: &[u16]) {
        let mut i = 0;
        while i < vals.len() {
            let v = vals[i] as u32;
            match v {
                0 => self.reset_pen(),
                1 => self.pen_attr |= ATTR_BOLD,
                2 => self.pen_attr |= ATTR_DIM,
                3 => self.pen_attr |= ATTR_ITALIC,
                4 | 21 => self.pen_attr |= ATTR_UNDERLINE,
                7 => self.pen_attr |= ATTR_REVERSE,
                8 => self.pen_attr |= ATTR_HIDDEN,
                9 => self.pen_attr |= ATTR_STRIKE,
                22 => self.pen_attr &= !(ATTR_BOLD | ATTR_DIM),
                23 => self.pen_attr &= !ATTR_ITALIC,
                24 => self.pen_attr &= !ATTR_UNDERLINE,
                25 => {}
                27 => self.pen_attr &= !ATTR_REVERSE,
                28 => self.pen_attr &= !ATTR_HIDDEN,
                29 => self.pen_attr &= !ATTR_STRIKE,
                30..=37 => self.pen_fg = v - 30,
                38 => {
                    if let Some((color, used)) = extended_color(&vals[i + 1..]) {
                        self.pen_fg = color;
                        i += used;
                    }
                }
                39 => self.pen_fg = DEFAULT_FG,
                40..=47 => self.pen_bg = v - 40,
                48 => {
                    if let Some((color, used)) = extended_color(&vals[i + 1..]) {
                        self.pen_bg = color;
                        i += used;
                    }
                }
                49 => self.pen_bg = DEFAULT_BG,
                90..=97 => self.pen_fg = v - 90 + 8,
                100..=107 => self.pen_bg = v - 100 + 8,
                _ => {}
            }
            i += 1;
        }
    }

    fn csi_save(&mut self) {
        self.saved_cursor = Some(self.save_cursor());
    }

    fn csi_restore(&mut self) {
        if let Some(sc) = self.saved_cursor {
            self.restore_cursor(sc);
        }
    }

    fn report_cursor(&mut self) {
        let x = self.cursor_x + 1;
        let y = self.cursor_y + 1;
        self.pending
            .extend_from_slice(format!("\x1b[{y};{x}R").as_bytes());
    }

    fn next_tab(&mut self) {
        let mut x = (self.cursor_x + 1).min(self.cols - 1);
        while x + 1 < self.cols && !self.tabs[x] {
            x += 1;
        }
        self.cursor_x = x;
        self.wrap_pending = false;
    }

    fn prev_tab(&mut self) {
        let mut x = self.cursor_x;
        while x > 0 {
            x -= 1;
            if self.tabs[x] {
                break;
            }
        }
        self.cursor_x = x;
        self.wrap_pending = false;
    }
}

fn default_tabs(cols: usize) -> Vec<bool> {
    let mut tabs = vec![false; cols];
    let mut x = 8;
    while x < cols {
        tabs[x] = true;
        x += 8;
    }
    tabs
}

fn resize_rows(rows: &mut Vec<Row>, cols: usize, new_rows: usize) {
    rows.truncate(new_rows);
    for row in rows.iter_mut() {
        row.resize(cols);
    }
    while rows.len() < new_rows {
        rows.push(Row::blank(cols));
    }
}

/// Parse the tail of an SGR 38/48 sequence: `5;n` or `2;r;g;b`.
/// Returns the encoded color and how many values were consumed.
fn extended_color(vals: &[u16]) -> Option<(u32, usize)> {
    match vals.first().copied()? {
        5 => {
            let n = *vals.get(1)? as u32;
            Some((n & 0xFF, 2))
        }
        2 => {
            let r = *vals.get(1)? as u32 & 0xFF;
            let g = *vals.get(2)? as u32 & 0xFF;
            let b = *vals.get(3)? as u32 & 0xFF;
            Some((DIRECT | (r << 16) | (g << 8) | b, 4))
        }
        _ => None,
    }
}

/// The parser and terminal state have to be separate values so the parser
/// can hold a mutable borrow of the terminal while feeding bytes.
pub struct Vt {
    parser: vte::Parser,
    pub term: Terminal,
}

impl Vt {
    pub fn new(cols: usize, rows: usize, scrollback: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            term: Terminal::new(cols, rows, scrollback),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let Vt { parser, term } = self;
        parser.advance(term, bytes);
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.term.resize(cols, rows);
    }
}

impl Perform for Terminal {
    fn print(&mut self, c: char) {
        let width = UnicodeWidthChar::width(c).unwrap_or(1);
        if width == 0 {
            // Combining marks are dropped (no cell composition support).
            return;
        }
        let width = width.min(2).min(self.cols);

        if self.wrap_pending {
            self.wrap_pending = false;
            if self.modes.wrap {
                self.cursor_x = 0;
                self.linefeed();
            }
        }
        if self.cursor_x + width > self.cols {
            if self.modes.wrap {
                self.cursor_x = 0;
                self.linefeed();
            } else {
                self.cursor_x = self.cols.saturating_sub(width);
            }
        }

        let x = self.cursor_x;
        let y = self.cursor_y;
        if self.modes.insert {
            self.insert_cells(y, x, width);
        }
        self.clear_wide_at(y, x);
        if width == 2 && x + 1 < self.cols {
            self.clear_wide_at(y, x + 1);
        }

        let fg = self.pen_fg;
        let bg = self.pen_bg;
        let attr = self.pen_attr;
        {
            let row = &mut self.screen[y];
            row.cells[x] = Cell::new(c, fg, bg, attr & !ATTR_WIDE_CONT);
            if width == 2 {
                row.cells[x + 1] =
                    Cell::new('\0', fg, bg, (attr & !ATTR_WIDE_CONT) | ATTR_WIDE_CONT);
            }
        }
        self.last_char = c;

        self.cursor_x = x + width;
        if self.cursor_x >= self.cols {
            self.cursor_x = self.cols - 1;
            if self.modes.wrap {
                self.wrap_pending = true;
            }
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell = true,
            0x08 => {
                if self.cursor_x > 0 {
                    self.cursor_x -= 1;
                }
                self.wrap_pending = false;
            }
            0x09 => self.next_tab(),
            0x0A | 0x0B | 0x0C => self.linefeed(),
            0x0D => {
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            0x0E | 0x0F => {}
            0x18 | 0x1A => {}
            0x84 => self.linefeed(),
            0x85 => {
                self.cursor_x = 0;
                self.linefeed();
            }
            0x88 => {
                if self.cursor_x < self.cols {
                    self.tabs[self.cursor_x] = true;
                }
            }
            0x8D => self.reverse_index(),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        let private = intermediates.first().copied() == Some(b'?');
        let space = intermediates.first().copied() == Some(b' ');
        let vals: Vec<u16> = params.iter().flatten().copied().collect();
        let p = |i: usize, default: usize| -> usize {
            match vals.get(i).copied() {
                Some(0) | None => default,
                Some(v) => v as usize,
            }
        };
        let raw = |i: usize| vals.get(i).copied().unwrap_or(0) as usize;

        match action {
            'A' => self.move_up(p(0, 1)),
            'B' => self.move_down(p(0, 1)),
            'C' => {
                self.cursor_x = (self.cursor_x + p(0, 1)).min(self.cols - 1);
                self.wrap_pending = false;
            }
            'D' => {
                self.cursor_x = self.cursor_x.saturating_sub(p(0, 1));
                self.wrap_pending = false;
            }
            'E' => {
                self.move_down(p(0, 1));
                self.cursor_x = 0;
            }
            'F' => {
                self.move_up(p(0, 1));
                self.cursor_x = 0;
            }
            'G' | '`' => {
                self.cursor_x = p(0, 1).saturating_sub(1).min(self.cols - 1);
                self.wrap_pending = false;
            }
            'H' | 'f' => {
                let mut row = p(0, 1).saturating_sub(1);
                let col = p(1, 1).saturating_sub(1).min(self.cols - 1);
                if self.modes.origin {
                    row += self.scroll_top;
                    row = row.min(self.scroll_bot.saturating_sub(1));
                } else {
                    row = row.min(self.rows - 1);
                }
                self.cursor_x = col;
                self.cursor_y = row;
                self.wrap_pending = false;
            }
            'I' => self.next_tab(),
            'J' => {
                let mode = raw(0);
                self.erase_display(mode);
            }
            'K' => {
                let mode = raw(0);
                self.erase_line(self.cursor_y, mode);
            }
            'L' => self.insert_lines(p(0, 1)),
            'M' => self.delete_lines(p(0, 1)),
            'P' => self.delete_cells(self.cursor_y, self.cursor_x, p(0, 1)),
            '@' => self.insert_cells(self.cursor_y, self.cursor_x, p(0, 1)),
            'X' => self.erase_cells(self.cursor_y, self.cursor_x, p(0, 1)),
            'S' => self.scroll_up(p(0, 1)),
            'T' => self.scroll_down(p(0, 1)),
            'Z' => {
                for _ in 0..p(0, 1) {
                    self.prev_tab();
                }
            }
            'a' => {
                self.cursor_x = (self.cursor_x + p(0, 1)).min(self.cols - 1);
                self.wrap_pending = false;
            }
            'b' => {
                let ch = self.last_char;
                let n = p(0, 1).min(self.cols * self.rows);
                for _ in 0..n {
                    self.print(ch);
                }
            }
            'c' => {
                if intermediates.first().copied() == Some(b'>') {
                    self.pending.extend_from_slice(b"\x1b[>1;0;0c");
                } else {
                    self.pending.extend_from_slice(b"\x1b[?62;22c");
                }
            }
            'd' => {
                self.cursor_y = p(0, 1).saturating_sub(1).min(self.rows - 1);
                self.wrap_pending = false;
            }
            'e' => {
                self.cursor_y = (self.cursor_y + p(0, 1)).min(self.rows - 1);
                self.wrap_pending = false;
            }
            'g' => match raw(0) {
                0 => {
                    if self.cursor_x < self.cols {
                        self.tabs[self.cursor_x] = false;
                    }
                }
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            'h' => {
                for v in &vals {
                    self.set_mode(*v, true, private);
                }
            }
            'l' => {
                for v in &vals {
                    self.set_mode(*v, false, private);
                }
            }
            'm' => self.sgr(&vals),
            'n' => match raw(0) {
                5 => self.pending.extend_from_slice(b"\x1b[0n"),
                6 => self.report_cursor(),
                _ => {}
            },
            'r' => {
                let top = p(0, 1).saturating_sub(1);
                let bot = p(1, self.rows).min(self.rows);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bot = bot;
                    self.cursor_x = 0;
                    self.cursor_y = if self.modes.origin { top } else { 0 };
                    self.wrap_pending = false;
                }
            }
            's' => self.csi_save(),
            'u' => self.csi_restore(),
            't' => {
                if raw(0) == 18 {
                    self.pending.extend_from_slice(
                        format!("\x1b[8;{};{}t", self.rows, self.cols).as_bytes(),
                    );
                }
            }
            'q' if space => {}
            'q' if intermediates.first().copied() == Some(b'>') => {
                self.pending.extend_from_slice(
                    concat!("\x1bP>|ct ", env!("CARGO_PKG_VERSION"), "\x1b\\").as_bytes(),
                );
            }
            'p' if intermediates.first().copied() == Some(b'!') => self.soft_reset(),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(kind) = params.first() else { return };
        match *kind {
            b"0" | b"2" => {
                let mut title = Vec::new();
                for (i, part) in params.iter().skip(1).enumerate() {
                    if i > 0 {
                        title.push(b';');
                    }
                    title.extend_from_slice(part);
                }
                let title = String::from_utf8_lossy(&title);
                let cleaned: String = title.chars().filter(|c| !c.is_control()).collect();
                self.title = cleaned;
            }
            b"52" => {
                let Some(data) = params.get(2) else { return };
                if data == b"?" || data.len() > MAX_OSC_CLIPBOARD {
                    return;
                }
                if let Some(bytes) = base64_decode(data) {
                    if bytes.len() <= MAX_OSC_CLIPBOARD {
                        self.clipboard_store = Some(String::from_utf8_lossy(&bytes).into_owned());
                    }
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match byte {
            b'7' => self.csi_save(),
            b'8' if intermediates.first().copied() == Some(b'#') => {
                // DECALN
                for y in 0..self.rows {
                    for x in 0..self.cols {
                        self.screen[y].cells[x] = Cell::new('E', DEFAULT_FG, DEFAULT_BG, 0);
                    }
                }
                self.cursor_x = 0;
                self.cursor_y = 0;
                self.wrap_pending = false;
            }
            b'8' => self.csi_restore(),
            b'D' => self.linefeed(),
            b'E' => {
                self.cursor_x = 0;
                self.linefeed();
            }
            b'H' => {
                if self.cursor_x < self.cols {
                    self.tabs[self.cursor_x] = true;
                }
            }
            b'M' => self.reverse_index(),
            b'c' => self.hard_reset(),
            _ => {}
        }
    }
}

/// Minimal base64 decoder (OSC 52). Returns None on malformed input.
pub fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4 + 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &b in input {
        if b == b'=' || b == b'\n' || b == b'\r' {
            continue;
        }
        let v = val(b)?;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vt(cols: usize, rows: usize) -> Vt {
        Vt::new(cols, rows, 100)
    }

    #[test]
    fn prints_text() {
        let mut t = vt(10, 3);
        t.feed(b"hello");
        assert_eq!(t.term.screen_text()[0], "hello");
        assert_eq!((t.term.cursor_x, t.term.cursor_y), (5, 0));
    }

    #[test]
    fn wraps_at_column() {
        let mut t = vt(5, 3);
        t.feed(b"abcdef");
        assert_eq!(t.term.screen_text()[0], "abcde");
        assert_eq!(t.term.screen_text()[1], "f");
    }

    #[test]
    fn crlf_and_scroll() {
        let mut t = vt(5, 2);
        t.feed(b"a\r\nb\r\nc");
        assert_eq!(t.term.scrollback_len(), 1);
        assert_eq!(t.term.scrollback_text(), vec!["a"]);
        assert_eq!(t.term.screen_text(), vec!["b", "c"]);
    }

    #[test]
    fn sgr_colors() {
        let mut t = vt(10, 2);
        t.feed(b"\x1b[31;1mx\x1b[0m\x1b[38;5;123my\x1b[48;2;1;2;3mz");
        let row = &t.term.screen_text();
        assert_eq!(row[0], "xyz");
        // Colors are internal; make sure parsing consumed everything and we
        // didn't crash on extended colors.
        assert_eq!(t.term.cursor_x, 3);
    }

    #[test]
    fn cursor_movement() {
        let mut t = vt(10, 5);
        t.feed(b"\x1b[3;4Hx");
        assert_eq!(t.term.screen_text()[2], "   x");
        assert_eq!((t.term.cursor_x, t.term.cursor_y), (4, 2));
    }

    #[test]
    fn erase_display() {
        let mut t = vt(10, 3);
        t.feed(b"aaaaaaaaaa\r\nbbbbbbbbbb\r\ncccccccccc");
        t.feed(b"\x1b[2J");
        assert_eq!(t.term.screen_text(), vec!["", "", ""]);
    }

    #[test]
    fn insert_and_delete_chars() {
        let mut t = vt(10, 2);
        t.feed(b"abcdef");
        t.feed(b"\x1b[1;2H\x1b[2@");
        assert_eq!(t.term.screen_text()[0], "a  bcdef");
        t.feed(b"\x1b[1;1H\x1b[3P");
        assert_eq!(t.term.screen_text()[0], "bcdef");
    }

    #[test]
    fn scroll_region() {
        let mut t = vt(10, 5);
        t.feed(b"1\r\n2\r\n3\r\n4\r\n5");
        t.feed(b"\x1b[2;4r");
        t.feed(b"\x1b[4;1H\n");
        assert_eq!(t.term.scrollback_len(), 0);
        assert_eq!(t.term.screen_text(), vec!["1", "3", "4", "", "5"]);
    }

    #[test]
    fn alt_screen_roundtrip() {
        let mut t = vt(10, 3);
        t.feed(b"primary");
        t.feed(b"\x1b[?1049h");
        t.feed(b"alt");
        assert_eq!(t.term.screen_text()[0], "alt");
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.term.screen_text()[0], "primary");
        assert!(!t.term.alt_screen());
    }

    #[test]
    fn wide_chars() {
        let mut t = vt(6, 2);
        t.feed("你a".as_bytes());
        assert_eq!(t.term.screen_text()[0], "你a");
        assert_eq!(t.term.cursor_x, 3);
        t.feed(b"\x1b[1;2Hx");
        assert_eq!(t.term.screen_text()[0], " xa");
    }

    #[test]
    fn selection_text_roundtrip() {
        let mut t = vt(10, 4);
        t.feed(b"one\r\ntwo\r\nthree");
        let sel = Selection {
            anchor_line: 0,
            anchor_col: 0,
            head_line: 2,
            head_col: 5,
        };
        assert_eq!(t.term.selection_text(sel), "one\ntwo\nthree");
        let sel = Selection {
            anchor_line: 1,
            anchor_col: 1,
            head_line: 2,
            head_col: 2,
        };
        assert_eq!(t.term.selection_text(sel), "wo\nthr");
    }

    #[test]
    fn osc_title_and_clipboard() {
        let mut t = vt(10, 3);
        t.feed(b"\x1b]2;my title\x07");
        assert_eq!(t.term.title, "my title");
        t.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(t.term.clipboard_store.as_deref(), Some("hello"));
    }

    #[test]
    fn resize_keeps_content() {
        let mut t = vt(10, 3);
        t.feed(b"hello");
        t.term.resize(5, 2);
        assert_eq!(t.term.screen_text(), vec!["hello", ""]);
        t.term.resize(8, 4);
        assert_eq!(t.term.screen_text()[0], "hello");
    }

    #[test]
    fn shrink_keeps_bottom_with_cursor() {
        let mut t = vt(10, 5);
        t.feed(b"1\r\n2\r\n3\r\n4\r\n5");
        t.term.resize(10, 3);
        assert_eq!(t.term.screen_text(), vec!["3", "4", "5"]);
        assert_eq!(t.term.scrollback_text(), vec!["1", "2"]);
        assert_eq!(t.term.cursor_y, 2);
    }

    #[test]
    fn scrollback_limit() {
        let mut t = Vt::new(10, 2, 3);
        for i in 0..10 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        assert_eq!(t.term.scrollback_len(), 3);
        assert_eq!(t.term.scrollback_text(), vec!["line6", "line7", "line8"]);
    }

    #[test]
    fn device_status_reply() {
        let mut t = vt(10, 3);
        t.feed(b"\x1b[6n");
        assert_eq!(t.term.take_pending(), b"\x1b[1;1R");
    }
}
