//! CPU renderer: rasterizes glyphs with fontdue and blits them into the
//! softbuffer pixel buffer. Everything (including the scrollbar) is drawn by
//! this module; no GPU or compositor helpers are involved.

use std::collections::HashMap;

use fontdue::{Font, FontSettings, Metrics};

use crate::config::{Config, Rgb, Theme};
use crate::term::{Cell, DEFAULT_BG, DEFAULT_FG, DIRECT, Selection, Terminal};

pub const SB_WIDTH: usize = 6;
pub const SB_GAP: usize = 4;
pub const SB_TOTAL: usize = SB_WIDTH + SB_GAP;

struct Glyph {
    metrics: Metrics,
    bitmap: Vec<u8>,
}

pub struct Renderer {
    font: Font,
    px: f32,
    #[allow(dead_code)]
    logical_size: f32,
    scale: f64,
    pub cell_w: usize,
    pub cell_h: usize,
    pub baseline: i32,
    glyphs: HashMap<char, Glyph>,
}

pub struct RenderState {
    pub selection: Option<Selection>,
    pub cursor_on: bool,
    pub focused: bool,
}

/// Geometry of the scrollbar track and thumb, shared by the renderer and the
/// mouse handling code so clicks line up with what is drawn.
pub struct ScrollbarGeom {
    pub x: usize,
    pub y: usize,
    pub track_h: usize,
    pub thumb_h: usize,
    pub travel: usize,
    pub thumb_y: usize,
    pub sb_len: usize,
}

impl ScrollbarGeom {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x as f64 - 2.0
            && x < (self.x + SB_WIDTH) as f64 + 2.0
            && y >= self.y as f64
            && y < (self.y + self.track_h) as f64
    }

    pub fn on_thumb(&self, y: f64) -> bool {
        y >= self.thumb_y as f64 && y < (self.thumb_y + self.thumb_h) as f64
    }

    /// Convert a mouse y coordinate inside the track into a scroll offset.
    pub fn offset_at(&self, y: f64) -> usize {
        if self.travel == 0 || self.sb_len == 0 {
            return 0;
        }
        let rel =
            ((y - self.y as f64 - self.thumb_h as f64 / 2.0) / self.travel as f64).clamp(0.0, 1.0);
        ((1.0 - rel) * self.sb_len as f64).round() as usize
    }
}

pub fn scrollbar_geom(
    width: usize,
    height: usize,
    padding: f32,
    term: &Terminal,
) -> Option<ScrollbarGeom> {
    let sb_len = term.scrollback_len();
    if sb_len == 0 || term.alt_screen() {
        return None;
    }
    let pad = padding.max(0.0) as usize;
    let track_h = height.checked_sub(2 * pad)?;
    if track_h == 0 || width < SB_TOTAL {
        return None;
    }
    let total = sb_len + term.rows;
    let thumb_h = ((track_h * term.rows) / total).max(24).min(track_h);
    let travel = track_h - thumb_h;
    let frac = term.display_offset as f32 / sb_len as f32;
    let thumb_y = pad + (travel as f32 * (1.0 - frac)).round() as usize;
    Some(ScrollbarGeom {
        x: width.saturating_sub(pad + SB_WIDTH),
        y: pad,
        track_h,
        thumb_h,
        travel,
        thumb_y,
        sb_len,
    })
}

impl Renderer {
    pub fn new(data: &[u8], logical_size: f32, scale: f64) -> Result<Self, String> {
        let font = Font::from_bytes(data, FontSettings::default())
            .map_err(|e| format!("cannot parse font: {e}"))?;
        let mut r = Self {
            font,
            px: (logical_size as f64 * scale) as f32,
            logical_size,
            scale,
            cell_w: 1,
            cell_h: 1,
            baseline: 1,
            glyphs: HashMap::new(),
        };
        r.recompute()?;
        Ok(r)
    }

    pub fn set_size(&mut self, logical_size: f32, scale: f64) {
        self.logical_size = logical_size;
        self.scale = scale;
        self.px = (logical_size as f64 * scale) as f32;
        self.glyphs.clear();
        if self.recompute().is_err() {
            // Should never happen with a valid font; keep the old metrics.
        }
    }

    fn recompute(&mut self) -> Result<(), String> {
        let px = self.px.max(1.0);
        let lm = self
            .font
            .horizontal_line_metrics(px)
            .ok_or_else(|| "font has no horizontal metrics".to_string())?;
        let advance = self.font.metrics('M', px).advance_width;
        let advance = if advance > 0.0 { advance } else { px * 0.6 };
        self.cell_w = advance.round().max(1.0) as usize;
        self.cell_h = ((lm.ascent - lm.descent + lm.line_gap).ceil() as usize).max(1) + 1;
        self.baseline = lm.ascent.ceil() as i32;
        Ok(())
    }

    fn glyph(&mut self, ch: char) -> &Glyph {
        if !self.glyphs.contains_key(&ch) {
            if self.glyphs.len() > 4096 {
                self.glyphs.clear();
            }
            let (metrics, bitmap) = self.font.rasterize(ch, self.px);
            self.glyphs.insert(ch, Glyph { metrics, bitmap });
        }
        self.glyphs.get(&ch).expect("glyph just inserted")
    }

    pub fn render(
        &mut self,
        buf: &mut [u32],
        width: usize,
        height: usize,
        term: &Terminal,
        cfg: &Config,
        state: &RenderState,
    ) {
        if width == 0 || height == 0 || buf.len() < width * height {
            return;
        }
        let theme = &cfg.theme;
        let bg = theme.bg.packed();
        buf.fill(bg);

        let pad = cfg.padding.max(0.0) as usize;
        let text_w = width.saturating_sub(2 * pad + SB_TOTAL);
        let cols = term.cols.min((text_w / self.cell_w).max(1));
        let rows = term
            .rows
            .min((height.saturating_sub(2 * pad) / self.cell_h).max(1));
        let cursor_visible = term.modes.cursor_visible
            && term.display_offset == 0
            && term.cursor_x < cols
            && term.cursor_y < rows;
        let cursor_here = |ry: usize, x: usize| -> bool {
            cursor_visible
                && state.focused
                && state.cursor_on
                && ry == term.cursor_y
                && x == term.cursor_x
        };

        for ry in 0..rows {
            let y = pad + ry * self.cell_h;
            let Some(row) = term.visible_row(ry) else {
                continue;
            };
            let abs = term.abs_line(ry);
            let sel = state.selection.and_then(|s| s.cols_on(abs));

            // Background runs first: much less work than per-cell rects.
            let mut x = 0;
            while x < cols {
                let (_, run_bg) = cell_colors(row.cells[x], theme, sel, x, cursor_here(ry, x));
                let start = x;
                x += 1;
                while x < cols {
                    let (_, b2) = cell_colors(row.cells[x], theme, sel, x, cursor_here(ry, x));
                    if b2 != run_bg {
                        break;
                    }
                    x += 1;
                }
                fill_rect(
                    buf,
                    width,
                    height,
                    pad + start * self.cell_w,
                    y,
                    (x - start) * self.cell_w,
                    self.cell_h,
                    run_bg.packed(),
                );
            }

            for x in 0..cols {
                let cell = row.cells[x];
                if cell.is_wide_cont() {
                    continue;
                }
                let ch = cell.ch();
                if ch == ' ' || ch == '\0' {
                    continue;
                }
                let (fg, _) = cell_colors(cell, theme, sel, x, cursor_here(ry, x));
                let wide = cell.is_wide();
                let x0 = pad + x * self.cell_w;
                let fg_px = fg.packed();
                self.draw_glyph(
                    buf,
                    width,
                    height,
                    x0,
                    y,
                    ch,
                    fg_px,
                    cell.bold(),
                    cell.italic(),
                );
                if cell.underline() {
                    let uw = if wide { self.cell_w * 2 } else { self.cell_w };
                    fill_rect(
                        buf,
                        width,
                        height,
                        x0,
                        (y as i32 + self.baseline + 1).max(0) as usize,
                        uw,
                        (self.px / 14.0).round().max(1.0) as usize,
                        fg_px,
                    );
                }
                if cell.strike() {
                    fill_rect(
                        buf,
                        width,
                        height,
                        x0,
                        y + self.cell_h / 2,
                        if wide { self.cell_w * 2 } else { self.cell_w },
                        1,
                        fg_px,
                    );
                }
            }
        }

        // Hollow cursor when unfocused.
        if !state.focused && cursor_visible && term.modes.cursor_visible {
            let x = pad + term.cursor_x * self.cell_w;
            let y = pad + term.cursor_y * self.cell_h;
            let c = theme.cursor.packed();
            fill_rect(buf, width, height, x, y, self.cell_w, 1, c);
            fill_rect(
                buf,
                width,
                height,
                x,
                y + self.cell_h.saturating_sub(1),
                self.cell_w,
                1,
                c,
            );
            fill_rect(buf, width, height, x, y, 1, self.cell_h, c);
            fill_rect(
                buf,
                width,
                height,
                x + self.cell_w.saturating_sub(1),
                y,
                1,
                self.cell_h,
                c,
            );
        }

        if let Some(g) = scrollbar_geom(width, height, cfg.padding, term) {
            fill_rect(
                buf,
                width,
                height,
                g.x,
                g.y,
                SB_WIDTH,
                g.track_h,
                theme.scrollbar_track.packed(),
            );
            fill_rect(
                buf,
                width,
                height,
                g.x,
                g.thumb_y,
                SB_WIDTH,
                g.thumb_h,
                theme.scrollbar_thumb.packed(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &mut self,
        buf: &mut [u32],
        width: usize,
        height: usize,
        x: usize,
        y: usize,
        ch: char,
        color: u32,
        bold: bool,
        italic: bool,
    ) {
        let baseline = self.baseline;
        let g = self.glyph(ch);
        if g.metrics.width == 0 || g.metrics.height == 0 || g.bitmap.is_empty() {
            return;
        }
        let top = y as i32 + baseline - (g.metrics.ymin + g.metrics.height as i32);
        let left = x as i32 + g.metrics.xmin;
        let passes = if bold { 2 } else { 1 };
        for pass in 0..passes {
            for row in 0..g.metrics.height {
                let gy = top + row as i32;
                if gy < 0 || gy >= height as i32 {
                    continue;
                }
                let shear = if italic {
                    ((g.metrics.height - row) / 5) as i32
                } else {
                    0
                };
                let gx = left + pass as i32 + shear;
                if gx >= width as i32 {
                    continue;
                }
                let src = &g.bitmap[row * g.metrics.width..(row + 1) * g.metrics.width];
                let dst_row = &mut buf[gy as usize * width..(gy as usize + 1) * width];
                for (col, &alpha) in src.iter().enumerate() {
                    if alpha == 0 {
                        continue;
                    }
                    let px = gx + col as i32;
                    if px < 0 || px >= width as i32 {
                        continue;
                    }
                    let dst = &mut dst_row[px as usize];
                    *dst = blend(*dst, color, alpha as u32);
                }
            }
        }
    }
}

fn cell_colors(
    cell: Cell,
    theme: &Theme,
    sel: Option<(usize, usize)>,
    x: usize,
    cursor: bool,
) -> (Rgb, Rgb) {
    let mut fg = resolve_color(cell.fg, theme, true, cell.bold());
    let mut bg = resolve_color(cell.bg, theme, false, false);
    if cell.reverse() {
        std::mem::swap(&mut fg, &mut bg);
    }
    if cell.dim() {
        fg = fg.mix(bg, 0.5);
    }
    if cell.hidden() {
        fg = bg;
    }
    if let Some((start, end)) = sel {
        if x >= start && x <= end {
            fg = theme.selection_fg;
            bg = theme.selection_bg;
        }
    }
    if cursor {
        fg = theme.bg;
        bg = theme.cursor;
    }
    (fg, bg)
}

pub fn resolve_color(c: u32, theme: &Theme, is_fg: bool, bold: bool) -> Rgb {
    match c {
        DEFAULT_FG => theme.fg,
        DEFAULT_BG => theme.bg,
        _ if c & DIRECT != 0 => {
            let v = c & 0x00FF_FFFF;
            Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
        }
        _ => {
            let mut idx = (c & 0xFF) as usize;
            if bold && is_fg && idx < 8 {
                idx += 8;
            }
            palette_color(idx, theme)
        }
    }
}

fn palette_color(idx: usize, theme: &Theme) -> Rgb {
    if idx < 16 {
        theme.palette[idx]
    } else if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let level = |v: usize| if v == 0 { 0u8 } else { (55 + 40 * v) as u8 };
        Rgb(level(r), level(g), level(b))
    } else if idx < 256 {
        let v = (8 + (idx - 232) * 10) as u8;
        Rgb(v, v, v)
    } else {
        theme.fg
    }
}

pub fn fill_rect(
    buf: &mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    color: u32,
) {
    if rw == 0 || rh == 0 || x >= width || y >= height {
        return;
    }
    let x1 = (x + rw).min(width);
    let y1 = (y + rh).min(height);
    for row in y..y1 {
        let start = row * width;
        buf[start + x..start + x1].fill(color);
    }
}

fn blend(dst: u32, fg: u32, a: u32) -> u32 {
    let ia = 255 - a;
    let r = (((fg >> 16) & 0xFF) * a + ((dst >> 16) & 0xFF) * ia) / 255;
    let g = (((fg >> 8) & 0xFF) * a + ((dst >> 8) & 0xFF) * ia) / 255;
    let b = ((fg & 0xFF) * a + (dst & 0xFF) * ia) / 255;
    (r << 16) | (g << 8) | b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_cube() {
        let theme = Theme {
            fg: Rgb(255, 255, 255),
            bg: Rgb(0, 0, 0),
            cursor: Rgb(255, 255, 255),
            selection_fg: Rgb(255, 255, 255),
            selection_bg: Rgb(0, 0, 255),
            scrollbar_track: Rgb(0, 0, 0),
            scrollbar_thumb: Rgb(128, 128, 128),
            palette: [Rgb(0, 0, 0); 16],
        };
        assert_eq!(palette_color(16, &theme), Rgb(0, 0, 0));
        assert_eq!(palette_color(196, &theme), Rgb(255, 0, 0));
        assert_eq!(palette_color(232, &theme), Rgb(8, 8, 8));
        assert_eq!(palette_color(255, &theme), Rgb(238, 238, 238));
        assert_eq!(
            resolve_color(DIRECT | 0x123456, &theme, true, false),
            Rgb(0x12, 0x34, 0x56)
        );
    }
}
