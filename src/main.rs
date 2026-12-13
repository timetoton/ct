mod clipboard;
mod config;
mod pty;
mod render;
mod term;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Window};

use clipboard::{Clipboard, Kind};
use config::Config;
use render::{RenderState, Renderer};
use term::{Modes, Selection, Vt};

pub enum UserEvent {
    Data(Vec<u8>),
    Exit,
}

struct App {
    cfg: Config,
    base_font_size: f32,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    vt: Option<Vt>,
    pty: Option<pty::Pty>,
    renderer: Option<Renderer>,
    clipboard: Clipboard,
    size: PhysicalSize<u32>,
    scale: f64,
    mods: ModifiersState,
    focused: bool,
    selection: Option<Selection>,
    selecting: bool,
    selection_gesture: bool,
    scrollbar_drag: bool,
    mouse_pos: PhysicalPosition<f64>,
    pressed_button: Option<u8>,
    reported_press: bool,
    scroll_accum: f32,
    last_click: Option<(Instant, usize, usize, u8)>,
    blink_on: bool,
    next_blink: Instant,
    last_title: String,
    dirty: bool,
}

impl App {
    fn new(cfg: Config, proxy: EventLoopProxy<UserEvent>) -> Self {
        let base_font_size = cfg.font_size;
        let clipboard = Clipboard::new();
        if !clipboard.available() {
            eprintln!("ct: xclip/xsel not found; clipboard is internal only");
        }
        Self {
            cfg,
            base_font_size,
            proxy,
            window: None,
            context: None,
            surface: None,
            vt: None,
            pty: None,
            renderer: None,
            clipboard,
            size: PhysicalSize::new(1, 1),
            scale: 1.0,
            mods: ModifiersState::empty(),
            focused: true,
            selection: None,
            selecting: false,
            selection_gesture: false,
            scrollbar_drag: false,
            mouse_pos: PhysicalPosition::new(0.0, 0.0),
            pressed_button: None,
            reported_press: false,
            scroll_accum: 0.0,
            last_click: None,
            blink_on: true,
            next_blink: Instant::now() + Duration::from_millis(530),
            last_title: String::new(),
            dirty: true,
        }
    }

    fn grid_dims(&self) -> (usize, usize) {
        let Some(r) = self.renderer.as_ref() else {
            return (80, 24);
        };
        let pad = self.cfg.padding.max(0.0) as usize;
        let w = self.size.width as usize;
        let h = self.size.height as usize;
        let cols = (w.saturating_sub(2 * pad + render::SB_TOTAL) / r.cell_w).max(1);
        let rows = (h.saturating_sub(2 * pad) / r.cell_h).max(1);
        (cols.min(1000), rows.min(1000))
    }

    fn regrid(&mut self) {
        let (cols, rows) = self.grid_dims();
        if let Some(vt) = self.vt.as_mut() {
            if vt.term.cols != cols || vt.term.rows != rows {
                vt.resize(cols, rows);
                if let Some(p) = self.pty.as_ref() {
                    p.resize(cols, rows);
                }
                self.dirty = true;
            }
        }
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn poke_cursor(&mut self) {
        self.blink_on = true;
        self.next_blink = Instant::now() + Duration::from_millis(530);
    }

    fn write_pty(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(p) = self.pty.as_mut() {
            if p.write(data).is_err() {
                // Child is gone; the reader thread will report Exit.
            }
        }
    }

    fn scroll_lines(&mut self, lines: isize) {
        if let Some(vt) = self.vt.as_mut() {
            if vt.term.scroll_display(lines) {
                self.poke_cursor();
                self.dirty = true;
                self.request_redraw();
            }
        }
    }

    fn scroll_to(&mut self, offset: usize) {
        if let Some(vt) = self.vt.as_mut() {
            if vt.term.set_display_offset(offset) {
                self.dirty = true;
                self.request_redraw();
            }
        }
    }

    fn copy_selection(&mut self, kind: Kind) {
        let Some(vt) = self.vt.as_ref() else { return };
        let Some(sel) = self.selection else { return };
        let text = vt.term.selection_text(sel);
        if !text.is_empty() {
            self.clipboard.set(&text, kind);
        }
    }

    fn paste(&mut self, kind: Kind) {
        let Some(text) = self.clipboard.get(kind) else {
            return;
        };
        let bracketed = self
            .vt
            .as_ref()
            .map(|v| v.term.modes.bracketed_paste)
            .unwrap_or(false);
        let mut data = Vec::with_capacity(text.len() + 16);
        if bracketed {
            data.extend_from_slice(b"\x1b[200~");
        }
        // Terminals deliver line breaks as CR; a bare LF would make some
        // shells execute pasted text prematurely.
        let normalized = text
            .replace("\r\n", "\r")
            .replace('\n', "\r")
            .replace('\0', "");
        data.extend_from_slice(normalized.as_bytes());
        if bracketed {
            data.extend_from_slice(b"\x1b[201~");
        }
        if let Some(vt) = self.vt.as_mut() {
            vt.term.scroll_to_bottom();
        }
        self.write_pty(&data);
        self.poke_cursor();
        self.dirty = true;
        self.request_redraw();
    }

    fn zoom(&mut self, delta: f32) {
        let new = (self.cfg.font_size + delta).clamp(6.0, 72.0);
        if (new - self.cfg.font_size).abs() < f32::EPSILON {
            return;
        }
        self.cfg.font_size = new;
        self.apply_font_size();
    }

    fn zoom_reset(&mut self) {
        if (self.cfg.font_size - self.base_font_size).abs() > f32::EPSILON {
            self.cfg.font_size = self.base_font_size;
            self.apply_font_size();
        }
    }

    fn apply_font_size(&mut self) {
        if let Some(r) = self.renderer.as_mut() {
            r.set_size(self.cfg.font_size, self.scale);
        }
        self.regrid();
        self.poke_cursor();
        self.dirty = true;
        self.request_redraw();
    }

    fn mouse_cell(&self, pos: PhysicalPosition<f64>) -> (usize, usize) {
        let Some(vt) = self.vt.as_ref() else {
            return (0, 0);
        };
        let Some(r) = self.renderer.as_ref() else {
            return (0, 0);
        };
        let pad = self.cfg.padding.max(0.0) as f64;
        let col = ((pos.x - pad) / r.cell_w as f64).floor();
        let row = ((pos.y - pad) / r.cell_h as f64).floor();
        let col = col.clamp(0.0, vt.term.cols.saturating_sub(1) as f64) as usize;
        let row = row.clamp(0.0, vt.term.rows.saturating_sub(1) as f64) as usize;
        (col, row)
    }

    fn abs_line(&self, row: usize) -> usize {
        self.vt
            .as_ref()
            .map(|v| v.term.abs_line(row))
            .unwrap_or(row)
    }

    fn mouse_reporting(&self) -> Option<u8> {
        let vt = self.vt.as_ref()?;
        let mode = vt.term.modes.mouse_mode;
        if mode > 0 && !self.mods.shift_key() {
            Some(mode)
        } else {
            None
        }
    }

    fn send_mouse(&mut self, button: u8, press: bool, motion: bool, cell: (usize, usize)) {
        let Some(vt) = self.vt.as_ref() else { return };
        let sgr = vt.term.modes.mouse_sgr;
        let mut b = if motion { button + 32 } else { button };
        if self.mods.shift_key() {
            b += 4;
        }
        if self.mods.alt_key() {
            b += 8;
        }
        if self.mods.control_key() {
            b += 16;
        }
        let (col, row) = cell;
        let seq = if sgr {
            format!(
                "\x1b[<{};{};{}{}",
                b,
                col + 1,
                row + 1,
                if press { 'M' } else { 'm' }
            )
        } else {
            let b = if press { b } else { 3 + (b & 0b1111_1100) };
            let mut v = vec![0x1b, b'[', b'M'];
            v.push(32u8.wrapping_add(b));
            v.push(32u8.wrapping_add((col + 1).min(223) as u8));
            v.push(32u8.wrapping_add((row + 1).min(223) as u8));
            String::from_utf8_lossy(&v).into_owned()
        };
        self.write_pty(seq.as_bytes());
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => y,
            MouseScrollDelta::PixelDelta(p) => (p.y / 40.0) as f32,
        };
        if lines.abs() < 0.01 {
            return;
        }
        // Accumulate fractional deltas (touchpads) instead of turning every
        // tiny movement into a full scroll step.
        if self.scroll_accum != 0.0 && (lines > 0.0) != (self.scroll_accum > 0.0) {
            self.scroll_accum = 0.0;
        }
        self.scroll_accum += lines;
        let units = self.scroll_accum.abs().floor();
        if units < 1.0 {
            return;
        }
        self.scroll_accum -= units * self.scroll_accum.signum();
        let n = (units as usize).min(10);
        let up = lines > 0.0;
        let cell = self.mouse_cell(self.mouse_pos);

        if self.mouse_reporting().is_some() {
            let button = if up { 64 } else { 65 };
            for _ in 0..n {
                self.send_mouse(button, true, false, cell);
            }
            return;
        }
        let alt = self
            .vt
            .as_ref()
            .map(|v| v.term.alt_screen())
            .unwrap_or(false);
        if alt {
            // Alternate screen programs (less, vim, ...) scroll with arrows.
            let seq: &[u8] = if up { b"\x1b[A" } else { b"\x1b[B" };
            for _ in 0..n * 3 {
                self.write_pty(seq);
            }
        } else {
            self.scroll_lines(if up {
                (n * 3) as isize
            } else {
                -((n * 3) as isize)
            });
        }
    }

    fn scrollbar_geom(&self) -> Option<render::ScrollbarGeom> {
        let vt = self.vt.as_ref()?;
        render::scrollbar_geom(
            self.size.width as usize,
            self.size.height as usize,
            self.cfg.padding,
            &vt.term,
        )
    }

    fn select_word(&mut self, line: usize, col: usize) {
        let Some(vt) = self.vt.as_ref() else { return };
        let Some(row) = vt.term.line_at(line) else {
            return;
        };
        if row.cells.is_empty() {
            return;
        }
        let col = col.min(row.cells.len() - 1);
        let is_word = |c: char| c.is_alphanumeric() || "_-./:@~".contains(c);
        let ch = row.cells[col].ch();
        let (start, end) = if ch.is_whitespace() {
            let mut s = col;
            while s > 0 && row.cells[s - 1].ch().is_whitespace() {
                s -= 1;
            }
            let mut e = col;
            while e + 1 < row.cells.len() && row.cells[e + 1].ch().is_whitespace() {
                e += 1;
            }
            (s, e)
        } else {
            let word = is_word(ch);
            let mut s = col;
            while s > 0 && is_word(row.cells[s - 1].ch()) == word {
                s -= 1;
            }
            let mut e = col;
            while e + 1 < row.cells.len() && is_word(row.cells[e + 1].ch()) == word {
                e += 1;
            }
            (s, e)
        };
        self.selection = Some(Selection {
            anchor_line: line,
            anchor_col: start,
            head_line: line,
            head_col: end,
        });
        self.selection_gesture = true;
        self.dirty = true;
        self.request_redraw();
    }

    fn select_line(&mut self, line: usize) {
        let Some(vt) = self.vt.as_ref() else { return };
        let cols = vt.term.cols.saturating_sub(1);
        self.selection = Some(Selection {
            anchor_line: line,
            anchor_col: 0,
            head_line: line,
            head_col: cols,
        });
        self.selection_gesture = true;
        self.dirty = true;
        self.request_redraw();
    }

    fn left_press(&mut self, pos: PhysicalPosition<f64>) {
        let (col, row) = self.mouse_cell(pos);
        let line = self.abs_line(row);

        // Click count for double/triple click selection.
        let now = Instant::now();
        let count = match self.last_click {
            Some((t, l, c, n))
                if now.duration_since(t) < Duration::from_millis(400) && l == line && c == col =>
            {
                (n % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, line, col, count));

        if count == 2 {
            self.selecting = false;
            self.select_word(line, col);
        } else if count == 3 {
            self.selecting = false;
            self.select_line(line);
        } else {
            self.selection = Some(Selection::new(line, col));
            self.selecting = true;
            self.selection_gesture = true;
            self.dirty = true;
            self.request_redraw();
        }
    }

    fn left_release(&mut self) {
        if self.selecting {
            self.selecting = false;
        }
        if self.selection_gesture {
            self.selection_gesture = false;
            if self.selection.map(|s| !s.is_empty()).unwrap_or(false) {
                self.copy_selection(Kind::Primary);
            }
        }
    }

    fn handle_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let ctrl = self.mods.control_key();
        let shift = self.mods.shift_key();

        // Shortcuts are matched by physical key so they work on any layout.
        if ctrl && shift {
            if is_code(event, KeyCode::KeyC) {
                self.copy_selection(Kind::Clipboard);
                return;
            }
            if is_code(event, KeyCode::KeyV) {
                self.paste(Kind::Clipboard);
                return;
            }
            if is_code(event, KeyCode::KeyQ) {
                event_loop.exit();
                return;
            }
            if is_code(event, KeyCode::Equal) || is_code(event, KeyCode::NumpadAdd) {
                self.zoom(1.0);
                return;
            }
            if is_code(event, KeyCode::Minus) || is_code(event, KeyCode::NumpadSubtract) {
                self.zoom(-1.0);
                return;
            }
            if is_code(event, KeyCode::Digit0) || is_code(event, KeyCode::Numpad0) {
                self.zoom_reset();
                return;
            }

            let rows = self.vt.as_ref().map(|v| v.term.rows as isize).unwrap_or(24);
            match event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    self.scroll_lines(rows);
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    self.scroll_lines(-rows);
                    return;
                }
                Key::Named(NamedKey::ArrowUp) => {
                    self.scroll_lines(1);
                    return;
                }
                Key::Named(NamedKey::ArrowDown) => {
                    self.scroll_lines(-1);
                    return;
                }
                Key::Named(NamedKey::Home) => {
                    if let Some(vt) = self.vt.as_ref() {
                        let n = vt.term.scrollback_len() as isize + vt.term.rows as isize;
                        self.scroll_lines(n);
                    }
                    return;
                }
                Key::Named(NamedKey::End) => {
                    self.scroll_to(0);
                    return;
                }
                _ => {}
            }
        }

        if shift && !ctrl {
            match event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    let rows = self.vt.as_ref().map(|v| v.term.rows as isize).unwrap_or(24);
                    self.scroll_lines(rows);
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    let rows = self.vt.as_ref().map(|v| v.term.rows as isize).unwrap_or(24);
                    self.scroll_lines(-rows);
                    return;
                }
                Key::Named(NamedKey::Insert) => {
                    self.paste(Kind::Clipboard);
                    return;
                }
                _ => {}
            }
        }

        let modes = self.vt.as_ref().map(|v| v.term.modes).unwrap_or_default();
        if let Some(bytes) = encode_key(event, self.mods, modes) {
            if let Some(vt) = self.vt.as_mut() {
                vt.term.scroll_to_bottom();
            }
            self.write_pty(&bytes);
            self.poke_cursor();
            self.dirty = true;
            self.request_redraw();
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let Some(vt) = self.vt.as_mut() else { return };
        vt.feed(bytes);
        let pending = vt.term.take_pending();
        let clip = vt.term.clipboard_store.take();
        let title = vt.term.title.clone();
        let bell = vt.term.bell;
        vt.term.bell = false;
        if !pending.is_empty() {
            self.write_pty(&pending);
        }
        if let Some(text) = clip {
            self.clipboard.set(&text, Kind::Clipboard);
        }
        if bell {
            if let Some(w) = &self.window {
                w.request_user_attention(Some(winit::window::UserAttentionType::Informational));
            }
        }
        if !title.is_empty() && title != self.last_title {
            if let Some(w) = &self.window {
                w.set_title(&title);
            }
            self.last_title = title;
        }
        self.poke_cursor();
        self.dirty = true;
        self.request_redraw();
    }

    fn draw(&mut self) {
        if self.window.is_none() {
            return;
        }
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        let Some(vt) = self.vt.as_ref() else { return };
        let Some(r) = self.renderer.as_mut() else {
            return;
        };
        let width = self.size.width as usize;
        let height = self.size.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(_) => return,
        };
        let state = RenderState {
            selection: self.selection.filter(|s| !s.is_empty()),
            cursor_on: self.blink_on,
            focused: self.focused,
        };
        r.render(&mut buffer, width, height, &vt.term, &self.cfg, &state);
        if buffer.present().is_err() {
            // Transient X11 errors are fine; a new redraw will come.
        }
        self.dirty = false;
    }
}

fn is_code(event: &KeyEvent, code: KeyCode) -> bool {
    matches!(event.physical_key, PhysicalKey::Code(c) if c == code)
}

fn physical_letter(event: &KeyEvent) -> Option<char> {
    let PhysicalKey::Code(code) = event.physical_key else {
        return None;
    };
    let c = match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        _ => return None,
    };
    Some(c)
}

fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        '@' | ' ' | '`' | '2' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '7' | '/' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

fn cursor_key(code: u8, m: u8, app_cursor: bool) -> Vec<u8> {
    if m == 1 {
        if app_cursor {
            vec![0x1b, b'O', code]
        } else {
            vec![0x1b, b'[', code]
        }
    } else {
        format!("\x1b[1;{}{}", m, code as char).into_bytes()
    }
}

fn tilde(code: u16, m: u8) -> Vec<u8> {
    if m == 1 {
        format!("\x1b[{code}~").into_bytes()
    } else {
        format!("\x1b[{code};{m}~").into_bytes()
    }
}

fn function_key(n: u16, m: u8) -> Vec<u8> {
    match n {
        1..=4 => {
            let letter = b"PQRS"[(n - 1) as usize];
            if m == 1 {
                vec![0x1b, b'O', letter]
            } else {
                format!("\x1b[1;{}{}", m, letter as char).into_bytes()
            }
        }
        _ => {
            let code = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                12 => 24,
                _ => return Vec::new(),
            };
            tilde(code, m)
        }
    }
}

fn encode_key(event: &KeyEvent, mods: ModifiersState, modes: Modes) -> Option<Vec<u8>> {
    let ctrl = mods.control_key();
    let alt = mods.alt_key();
    let shift = mods.shift_key();
    let m = 1 + shift as u8 + (alt as u8) * 2 + (ctrl as u8) * 4;
    let with_alt = |mut v: Vec<u8>| {
        if alt {
            v.insert(0, 0x1b);
        }
        v
    };

    match &event.logical_key {
        Key::Named(named) => match named {
            NamedKey::Enter => Some(with_alt(vec![b'\r'])),
            NamedKey::Tab => Some(with_alt(if shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            })),
            NamedKey::Backspace => Some(with_alt(vec![0x7f])),
            NamedKey::Escape => Some(with_alt(vec![0x1b])),
            NamedKey::Space => {
                if ctrl {
                    Some(if alt { vec![0x1b, 0] } else { vec![0] })
                } else {
                    Some(with_alt(vec![b' ']))
                }
            }
            NamedKey::ArrowUp => Some(cursor_key(b'A', m, modes.app_cursor)),
            NamedKey::ArrowDown => Some(cursor_key(b'B', m, modes.app_cursor)),
            NamedKey::ArrowRight => Some(cursor_key(b'C', m, modes.app_cursor)),
            NamedKey::ArrowLeft => Some(cursor_key(b'D', m, modes.app_cursor)),
            NamedKey::Home => Some(cursor_key(b'H', m, modes.app_cursor)),
            NamedKey::End => Some(cursor_key(b'F', m, modes.app_cursor)),
            NamedKey::Insert => Some(tilde(2, m)),
            NamedKey::Delete => Some(tilde(3, m)),
            NamedKey::PageUp => Some(tilde(5, m)),
            NamedKey::PageDown => Some(tilde(6, m)),
            NamedKey::F1 => Some(function_key(1, m)),
            NamedKey::F2 => Some(function_key(2, m)),
            NamedKey::F3 => Some(function_key(3, m)),
            NamedKey::F4 => Some(function_key(4, m)),
            NamedKey::F5 => Some(function_key(5, m)),
            NamedKey::F6 => Some(function_key(6, m)),
            NamedKey::F7 => Some(function_key(7, m)),
            NamedKey::F8 => Some(function_key(8, m)),
            NamedKey::F9 => Some(function_key(9, m)),
            NamedKey::F10 => Some(function_key(10, m)),
            NamedKey::F11 => Some(function_key(11, m)),
            NamedKey::F12 => Some(function_key(12, m)),
            _ => event.text.as_ref().map(|t| with_alt(t.as_bytes().to_vec())),
        },
        Key::Character(s) => {
            if ctrl {
                let ch = s.chars().next().or_else(|| physical_letter(event));
                if let Some(b) = ch.and_then(ctrl_byte) {
                    return Some(if alt { vec![0x1b, b] } else { vec![b] });
                }
            }
            let bytes = event
                .text
                .as_ref()
                .map(|t| t.as_bytes().to_vec())
                .unwrap_or_else(|| s.as_bytes().to_vec());
            Some(with_alt(bytes))
        }
        _ => event.text.as_ref().map(|t| with_alt(t.as_bytes().to_vec())),
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("ct")
            .with_inner_size(PhysicalSize::new(1100, 700))
            .with_min_inner_size(PhysicalSize::new(200, 100));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("ct: cannot create window: {e}");
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);
        window.set_cursor(CursorIcon::Text);
        let scale = window.scale_factor();
        let size = window.inner_size();
        let font = match self.cfg.font_data() {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "ct: cannot read font {}: {e}\n\
                     set `font = /path/to/font.ttf` in ~/.config/ct/ct.conf",
                    self.cfg.font_path.display()
                );
                event_loop.exit();
                return;
            }
        };
        let renderer = match Renderer::new(&font, self.cfg.font_size, scale) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ct: {e}");
                event_loop.exit();
                return;
            }
        };
        drop(font);
        self.scale = scale;
        self.size = size;
        self.renderer = Some(renderer);
        let (cols, rows) = self.grid_dims();
        self.vt = Some(Vt::new(cols, rows, self.cfg.scrollback));

        let pty = match pty::Pty::spawn(&self.cfg.shell, cols, rows, self.proxy.clone()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("ct: cannot start {:?}: {e}", self.cfg.shell);
                event_loop.exit();
                return;
            }
        };
        self.pty = Some(pty);

        let context = match softbuffer::Context::new(window.clone()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ct: cannot create softbuffer context: {e}");
                event_loop.exit();
                return;
            }
        };
        let mut surface = match softbuffer::Surface::new(&context, window.clone()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ct: cannot create window surface: {e}");
                event_loop.exit();
                return;
            }
        };
        let (w, h) = (
            NonZeroU32::new(size.width.max(1)).unwrap(),
            NonZeroU32::new(size.height.max(1)).unwrap(),
        );
        if let Err(e) = surface.resize(w, h) {
            eprintln!("ct: surface resize failed: {e}");
            event_loop.exit();
            return;
        }
        self.context = Some(context);
        self.surface = Some(surface);
        self.window = Some(window);
        self.focused = true;
        self.next_blink = Instant::now() + Duration::from_millis(530);
        window_request_redraw(&self.window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Data(data) => self.feed(&data),
            UserEvent::Exit => event_loop.exit(),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    self.size = size;
                    if let Some(surface) = self.surface.as_mut() {
                        if let (Some(w), Some(h)) =
                            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
                        {
                            let _ = surface.resize(w, h);
                        }
                    }
                    self.regrid();
                    self.dirty = true;
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if (scale_factor - self.scale).abs() > f64::EPSILON {
                    self.scale = scale_factor;
                    if let Some(r) = self.renderer.as_mut() {
                        r.set_size(self.cfg.font_size, scale_factor);
                    }
                    self.regrid();
                    self.dirty = true;
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.mods = mods.state();
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.poke_cursor();
                self.dirty = true;
                self.request_redraw();
                let seq: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
                if self
                    .vt
                    .as_ref()
                    .map(|v| v.term.modes.focus_events)
                    .unwrap_or(false)
                {
                    self.write_pty(seq);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if !text.is_empty() {
                    if let Some(vt) = self.vt.as_mut() {
                        vt.term.scroll_to_bottom();
                    }
                    self.write_pty(text.as_bytes());
                    self.poke_cursor();
                    self.dirty = true;
                    self.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.handle_key(event_loop, &event),
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_pos = position;
                if self.scrollbar_drag {
                    if let Some(g) = self.scrollbar_geom() {
                        let off = g.offset_at(position.y);
                        self.scroll_to(off);
                    }
                } else if self.selecting {
                    let (col, row) = self.mouse_cell(position);
                    let line = self.abs_line(row);
                    if let Some(sel) = self.selection.as_mut() {
                        sel.head_line = line;
                        sel.head_col = col;
                    }
                    self.dirty = true;
                    self.request_redraw();
                } else if let Some(mode) = self.mouse_reporting() {
                    let held = self.pressed_button.is_some();
                    if mode == 3 || (mode == 2 && held) {
                        let b = self.pressed_button.unwrap_or(3);
                        let cell = self.mouse_cell(position);
                        self.send_mouse(b, true, true, cell);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pos = self.mouse_pos;
                let cell = self.mouse_cell(pos);
                let scrollbar = self.scrollbar_geom();
                let over_scrollbar = scrollbar
                    .as_ref()
                    .map(|g| g.contains(pos.x, pos.y))
                    .unwrap_or(false);

                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            if over_scrollbar {
                                if let Some(g) = scrollbar {
                                    if !g.on_thumb(pos.y) {
                                        self.scroll_to(g.offset_at(pos.y));
                                    }
                                    self.scrollbar_drag = true;
                                }
                            } else if self.mouse_reporting().is_some() {
                                self.selection_gesture = false;
                                self.pressed_button = Some(0);
                                self.reported_press = true;
                                self.send_mouse(0, true, false, cell);
                            } else {
                                self.pressed_button = Some(0);
                                self.left_press(pos);
                            }
                        }
                        ElementState::Released => {
                            self.scrollbar_drag = false;
                            self.pressed_button = None;
                            if self.reported_press {
                                self.reported_press = false;
                                self.selection_gesture = false;
                                self.send_mouse(0, false, false, cell);
                            } else {
                                self.left_release();
                            }
                        }
                    }
                } else if button == MouseButton::Middle {
                    if state == ElementState::Pressed {
                        if let Some(_b) = self.mouse_reporting() {
                            self.send_mouse(1, true, false, cell);
                        } else {
                            self.paste(Kind::Primary);
                        }
                    } else if self.mouse_reporting().is_some() {
                        self.send_mouse(1, false, false, cell);
                    }
                } else if button == MouseButton::Right {
                    if let Some(_b) = self.mouse_reporting() {
                        if state == ElementState::Pressed {
                            self.send_mouse(2, true, false, cell);
                        } else {
                            self.send_mouse(2, false, false, cell);
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            WindowEvent::RedrawRequested => self.draw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // An unfocused window draws a hollow, non-blinking cursor, so there
        // is no reason to wake up twice a second.
        if !self.focused {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let now = Instant::now();
        if now >= self.next_blink {
            self.blink_on = !self.blink_on;
            self.next_blink = now + Duration::from_millis(530);
            if self.vt.is_some() {
                self.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_blink));
    }
}

fn window_request_redraw(window: &Option<Arc<Window>>) {
    if let Some(w) = window {
        w.request_redraw();
    }
}

fn print_help() {
    println!(
        "ct {version} — minimal CPU-rendered terminal\n\
         \n\
         Usage: ct [OPTIONS] [COMMAND [ARGS...]]\n\
         \n\
         Options:\n\
           -e, -- COMMAND...     run COMMAND instead of the login shell\n\
           --config PATH         use PATH instead of ~/.config/ct/ct.conf\n\
           --font PATH           font file (TrueType/OpenType)\n\
           --size PX             font size in pixels (default 14)\n\
           --scrollback N        scrollback lines (default 2000, 0 disables)\n\
           --padding PX          window padding (default 6)\n\
           -h, --help            show this help\n\
           -V, --version         print version\n\
         \n\
         Keys:\n\
           Ctrl+Shift+C / Ctrl+Shift+V   copy / paste CLIPBOARD\n\
           Shift+Insert                  paste CLIPBOARD\n\
           Shift+mouse                   select while an app uses the mouse\n\
           Shift+PgUp/PgDn, Ctrl+Shift+Up/Down/Home/End   scroll\n\
           Ctrl+Shift+Plus/Minus/0       font size / reset\n\
           Ctrl+Shift+Q                  quit\n\
         \n\
         Config: ~/.config/ct/ct.conf (see README.md)\n",
        version = env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args = match config::parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ct: {e}");
            std::process::exit(2);
        }
    };
    if args.help {
        print_help();
        return;
    }
    if args.version {
        println!("ct {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let cfg = config::load(&args);
    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ct: cannot create event loop: {e}");
            std::process::exit(1);
        }
    };
    let proxy = event_loop.create_proxy();
    let mut app = App::new(cfg, proxy);
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("ct: {e}");
        std::process::exit(1);
    }
}
