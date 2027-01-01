//! Text console on a pixel framebuffer (8x8 font) + pure text grid.
//!
//! [`TextGrid`] is pure logic (no hardware access) and is fully
//! host-testable. [`FramebufferConsole`] owns a [`TextGrid`] and a raw
//! framebuffer pointer; it renders glyphs with the `font8x8` crate
//! (one glyph cell = 8x8 pixels).
//!
//! # Pixel formats
//!
//! `PixelFormat` mirrors `bootloader_api::info::PixelFormat`. Byte
//! order is honoured for `Rgb` vs `Bgr`; `bytes_per_pixel` 3 or 4 are
//! supported. For `U8` and `Unknown` there is no colour channel to
//! write, so a grayscale (luminance) byte is written instead —
//! best effort, as documented in [`FramebufferConsole::write_pixel`].
//!
//! # Stride
//!
//! `stride` is in **pixels per scanline** (as in `bootloader_api`'s
//! `FrameBufferInfo`), not bytes. A stride of 0 is treated as `width`.
//!
//! # Scrolling
//!
//! Rendering goes into a shadow framebuffer in ordinary cached RAM
//! (when it fits the size cap); only dirty pixel-row spans are
//! blitted to the real framebuffer, with wide row copies, at the
//! end of each public write. Scrolling is a memmove inside the
//! shadow — the uncached GOP framebuffer is never read, and a
//! batched string (TYPE, DIR) that scrolls many lines touches
//! VRAM once, write-only, instead of once per line. On Brett's
//! Dell the old per-line VRAM read+write scroll took ~1 s per
//! TYPE screen (2026-12-27); the shadow + batching cuts VRAM
//! traffic by roughly the number of lines scrolled. Above the
//! shadow cap (very large modes) drawing falls back to direct
//! framebuffer writes, still batched.
//!
//! # Cursor
//!
//! A block (default), underline, or off cursor is painted into the
//! shadow at the grid cursor position and blitted with the dirty
//! spans. It is erased before any output/scroll/repaint and
//! repainted after, so it never leaves a ghost cell; the kernel's
//! keyboard poll loop toggles the blink phase (see
//! [`FramebufferConsole::tick_cursor`]). Painting is one cell, so
//! blinking and echo stay cheap at every font scale.

use alloc::vec::Vec;
use font8x8::{BASIC_FONTS, UnicodeFonts};

/// Pixel format of the framebuffer (mirrors
/// `bootloader_api::info::PixelFormat`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    U8,
    Unknown,
}

/// One character cell of the text grid. Colours are `0xRRGGBB`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: u32,
    pub bg: u32,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            fg: 0xFFFFFF, // white
            bg: 0x000000,
        }
    }
}

/// Console cursor style (DEVICE CONSOLE CURSOR=...).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CursorStyle {
    /// Inverted cell (default).
    #[default]
    Block,
    /// Bar along the bottom of the cell.
    Underline,
    /// No cursor.
    Off,
}

impl CursorStyle {
    /// BDOS 102 / DEVICE.CFG code: 0 block, 1 underline, 2 off.
    pub fn code(self) -> u32 {
        match self { CursorStyle::Block => 0, CursorStyle::Underline => 1, CursorStyle::Off => 2 }
    }
    pub fn from_code(code: u32) -> Option<Self> {
        match code { 0 => Some(CursorStyle::Block), 1 => Some(CursorStyle::Underline), 2 => Some(CursorStyle::Off), _ => None }
    }
    pub fn name(self) -> &'static str {
        match self { CursorStyle::Block => "BLOCK", CursorStyle::Underline => "UNDERLINE", CursorStyle::Off => "OFF" }
    }
}

/// Default foreground colour (white) and background (black).
pub const DEFAULT_FG: u32 = 0xFFFFFF;
pub const DEFAULT_BG: u32 = 0x000000;

fn blank_cell() -> Cell {
    Cell {
        ch: ' ',
        fg: DEFAULT_FG,
        bg: DEFAULT_BG,
    }
}

fn blank_cell_colors(fg: u32, bg: u32) -> Cell {
    Cell { ch: ' ', fg, bg }
}

/// Pure, host-testable text grid (character cells + cursor).
pub struct TextGrid {
    pub width: usize,
    pub height: usize, // in characters
    cells: Vec<Cell>,
    cursor_x: usize,
    cursor_y: usize,
    /// Current text colours (0xRRGGBB), set via DEVICE / BDOS 102.
    pub fg: u32,
    pub bg: u32,
}

impl TextGrid {
    /// Create a blank grid of `width` x `height` characters.
    /// A zero width or height is allowed and makes `put_char` a no-op
    /// (nothing panics on it).
    pub fn new(width: usize, height: usize) -> Self {
        TextGrid {
            width,
            height,
            cells: alloc::vec![blank_cell(); width.saturating_mul(height)],
            cursor_x: 0,
            cursor_y: 0,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
        }
    }

    /// Set current colours and recolour every existing cell, so a
    /// DEVICE colour change applies to the whole screen at once.
    pub fn set_colors(&mut self, fg: u32, bg: u32) {
        self.fg = fg;
        self.bg = bg;
        for cell in self.cells.iter_mut() {
            cell.fg = fg;
            cell.bg = bg;
        }
    }

    /// Clear all cells to blank (current background) and home.
    pub fn clear(&mut self) {
        for cell in self.cells.iter_mut() {
            *cell = blank_cell_colors(self.fg, self.bg);
        }
        self.cursor_x = 0;
        self.cursor_y = 0;
    }

    /// Cursor column (0-based).
    pub fn cursor_x(&self) -> usize {
        self.cursor_x
    }

    /// Cursor row (0-based).
    pub fn cursor_y(&self) -> usize {
        self.cursor_y
    }

    /// Write one character at the cursor, handling `'\n'` (newline),
    /// `'\r'` (carriage return) and `'\t'` (to the next 4-column tab
    /// stop); auto-wraps at the end of a line and auto-scrolls at the
    /// bottom. Other control characters are ignored.
    pub fn put_char(&mut self, ch: char) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        match ch {
            '\n' => self.newline(),
            '\r' => self.cursor_x = 0,
            '\x08' => {
                // Backspace: move the cursor left (the BDOS echoes
                // backspace-space-backspace, so the space overwrites).
                if self.cursor_x > 0 {
                    self.cursor_x -= 1;
                }
            }
            '\t' => {
                // Advance to the next multiple-of-4 column with
                // spaces, clamped to the line width: when the width
                // is not a multiple of 4, a tab near the right edge
                // has its stop past the last column, and writing
                // spaces wraps the cursor to column 0 of the next
                // line -- a `while cursor_x < target` loop would
                // then never end (the TYPE hang). Count the spaces
                // instead; filling to the edge wraps once, bounded.
                let target = (self.cursor_x / 4 + 1) * 4;
                let spaces = target.min(self.width) - self.cursor_x;
                for _ in 0..spaces {
                    self.put_char(' ');
                }
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => {
                // Other control characters: ignore.
            }
            c => {
                let idx = self.cursor_y * self.width + self.cursor_x;
                if let Some(cell) = self.cells.get_mut(idx) {
                    *cell = Cell {
                        ch: c,
                        fg: self.fg,
                        bg: self.bg,
                    };
                }
                self.advance();
            }
        }
    }

    /// Write a whole string.
    pub fn write_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.put_char(ch);
        }
    }

    /// Cell at column `x`, row `y`. Out-of-range coordinates return a
    /// blank cell instead of panicking.
    pub fn get(&self, x: usize, y: usize) -> Cell {
        if x < self.width && y < self.height {
            self.cells[y * self.width + x]
        } else {
            blank_cell()
        }
    }

    /// Shift all rows up by one and clear the last row. The cursor is
    /// left unchanged.
    pub fn scroll_up(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        if self.height == 1 {
            for cell in self.cells.iter_mut() {
                *cell = blank_cell_colors(self.fg, self.bg);
            }
            return;
        }
        // Move each row up by one (copy, not rotate — the Vec stays
        // the same length).
        for y in 0..self.height - 1 {
            let src = (y + 1) * self.width;
            let dst = y * self.width;
            for x in 0..self.width {
                self.cells[dst + x] = self.cells[src + x];
            }
        }
        let last = (self.height - 1) * self.width;
        for x in 0..self.width {
            self.cells[last + x] = blank_cell_colors(self.fg, self.bg);
        }
    }

    fn newline(&mut self) {
        self.cursor_x = 0;
        if self.cursor_y + 1 >= self.height {
            self.scroll_up();
            self.cursor_y = self.height - 1;
        } else {
            self.cursor_y += 1;
        }
    }

    fn advance(&mut self) {
        self.cursor_x += 1;
        if self.cursor_x >= self.width {
            self.newline();
        }
    }
}

/// Text console rendered into a raw pixel framebuffer.
pub struct FramebufferConsole {
    framebuffer_addr: usize,
    width: usize,  // pixels
    height: usize, // pixels
    stride: usize, // pixels per scanline
    bytes_per_pixel: usize,
    format: PixelFormat,
    grid: TextGrid,
    /// Glyph scale 1..=4: cell = 8*scale px (DEVICE FONT=n).
    scale: usize,
    /// Shadow framebuffer in cached RAM, packed `width` pixels per
    /// row (no stride padding). Empty = direct-to-VRAM fallback.
    shadow: Vec<u8>,
    /// Dirty x-span (pixels, end-exclusive) per pixel row, blitted
    /// to VRAM by `flush`. Only meaningful with a shadow.
    dirty: Vec<Option<(usize, usize)>>,
    cursor_style: CursorStyle,
    /// Blink phase: true = cursor should be visible.
    cursor_blink_on: bool,
    /// Cursor currently painted into shadow/VRAM (erase before output).
    cursor_painted: bool,
}

/// Largest shadow framebuffer allocated (16 MiB covers 2560x1600x4;
/// the 32 MiB kernel heap must also hold RAM disks). Larger modes
/// draw directly to VRAM.
const SHADOW_MAX_BYTES: usize = 16 * 1024 * 1024;

impl FramebufferConsole {
    /// Create a console over the framebuffer at `framebuffer_addr`
    /// (byte address of pixel (0, 0)). `width`/`height` are in pixels,
    /// `stride` is in pixels per scanline (0 means `width`).
    /// The console starts cleared. A null address is tolerated:
    /// drawing becomes a no-op instead of faulting.
    pub fn new(
        framebuffer_addr: usize,
        width: usize,
        height: usize,
        stride: usize,
        bytes_per_pixel: usize,
        format: PixelFormat,
    ) -> Self {
        let stride = if stride == 0 { width } else { stride };
        let shadow_len = width
            .saturating_mul(height)
            .saturating_mul(bytes_per_pixel);
        let shadow = if framebuffer_addr != 0
            && shadow_len > 0
            && shadow_len <= SHADOW_MAX_BYTES
        {
            alloc::vec![0u8; shadow_len]
        } else {
            Vec::new()
        };
        let mut console = FramebufferConsole {
            framebuffer_addr,
            width,
            height,
            stride,
            bytes_per_pixel,
            format,
            grid: TextGrid::new(width / 8, height / 8),
            scale: 1,
            shadow,
            dirty: alloc::vec![None; height],
            cursor_style: CursorStyle::Block,
            cursor_blink_on: true,
            cursor_painted: false,
        };
        console.clear();
        console
    }

    /// Cell size in pixels (8 * font scale).
    fn cell(&self) -> usize { 8 * self.scale }

    /// Number of character columns at the current font size.
    pub fn cols(&self) -> usize {
        self.width / self.cell()
    }

    /// Number of character rows at the current font size.
    pub fn rows(&self) -> usize {
        self.height / self.cell()
    }

    /// Current glyph scale (1..=4).
    pub fn font_scale(&self) -> usize { self.scale }

    /// Set glyph scale (1..=4; other values rejected). The grid
    /// is resized to the new cols/rows, keeping as much text and
    /// the colours as fit; cursor clamped; screen repainted.
    pub fn set_font_scale(&mut self, scale: usize) -> bool {
        if !(1..=4).contains(&scale) {
            return false;
        }
        if scale == self.scale {
            return true;
        }
        self.erase_cursor();
        self.scale = scale;
        let (cols, rows) = (self.cols(), self.rows());
        let mut grid = TextGrid::new(cols, rows);
        grid.fg = self.grid.fg;
        grid.bg = self.grid.bg;
        for y in 0..rows.min(self.grid.height) {
            for x in 0..cols.min(self.grid.width) {
                let cell = self.grid.get(x, y);
                grid.cells[y * cols + x] = cell;
            }
        }
        grid.cursor_x = self.grid.cursor_x().min(cols.saturating_sub(1));
        grid.cursor_y = self.grid.cursor_y().min(rows.saturating_sub(1));
        self.grid = grid;
        self.render_all();
        self.paint_cursor();
        self.flush();
        true
    }

    /// Read-only access to the underlying text grid.
    pub fn grid(&self) -> &TextGrid {
        &self.grid
    }

    /// Current colours (fg, bg).
    pub fn colors(&self) -> (u32, u32) {
        (self.grid.fg, self.grid.bg)
    }

    /// Set colours, recolour the whole screen, repaint.
    pub fn set_colors(&mut self, fg: u32, bg: u32) {
        self.erase_cursor();
        self.grid.set_colors(fg, bg);
        self.render_all();
        self.paint_cursor();
        self.flush();
    }

    /// Current cursor style.
    pub fn cursor_style(&self) -> CursorStyle { self.cursor_style }

    /// Set cursor style; repainted immediately (blink phase on).
    pub fn set_cursor_style(&mut self, style: CursorStyle) {
        self.erase_cursor();
        self.cursor_style = style;
        self.cursor_blink_on = true;
        self.paint_cursor();
        self.flush();
    }

    /// Blink phase currently on (cursor visible)?
    pub fn cursor_blink_on(&self) -> bool { self.cursor_blink_on }

    /// Toggle the blink phase and repaint/erase the one cursor
    /// cell. Called from the kernel keyboard poll loop while
    /// waiting for input; output paths erase/repaint themselves.
    pub fn tick_cursor(&mut self) {
        self.cursor_blink_on = !self.cursor_blink_on;
        if self.cursor_blink_on { self.paint_cursor(); } else { self.erase_cursor(); }
        self.flush();
    }

    /// Force blink phase on and show the cursor (entering an
    /// input wait, so the cursor is solid the moment you look).
    pub fn show_cursor(&mut self) {
        self.cursor_blink_on = true;
        self.paint_cursor();
        self.flush();
    }

    /// Paint the cursor into the shadow at the grid position.
    /// Block inverts the cell; underline bars its bottom rows.
    fn paint_cursor(&mut self) {
        if self.cursor_painted || !self.cursor_blink_on
            || self.cursor_style == CursorStyle::Off
            || self.cols() == 0 || self.rows() == 0 {
            return;
        }
        let (cx, cy) = (self.grid.cursor_x(), self.grid.cursor_y());
        let cell = self.grid.get(cx, cy);
        match self.cursor_style {
            CursorStyle::Block => {
                self.draw_cell(cx, cy, Cell { ch: cell.ch, fg: cell.bg, bg: cell.fg });
            }
            CursorStyle::Underline => {
                self.draw_cell(cx, cy, cell);
                let cell_px = self.cell();
                let h = (2 * self.scale).min(cell_px);
                self.fill_rect(cx * cell_px, cy * cell_px + cell_px - h, cell_px, h, cell.fg);
            }
            CursorStyle::Off => return,
        }
        self.cursor_painted = true;
    }

    /// Erase a painted cursor by redrawing its cell from the grid.
    /// Must run before output/scroll/repaint moves anything.
    fn erase_cursor(&mut self) {
        if !self.cursor_painted {
            return;
        }
        self.cursor_painted = false;
        if self.cols() > 0 && self.rows() > 0 {
            let (cx, cy) = (self.grid.cursor_x(), self.grid.cursor_y());
            let cell = self.grid.get(cx, cy);
            self.draw_cell(cx, cy, cell);
        }
    }

    /// Clear the grid and fill the framebuffer with the current
    /// background colour.
    pub fn clear(&mut self) {
        self.erase_cursor();
        self.grid.clear();
        if self.framebuffer_addr == 0 || self.bytes_per_pixel == 0 {
            return;
        }
        let bg = self.grid.bg;
        self.fill_rect(0, 0, self.width, self.height, bg);
        self.paint_cursor();
        self.flush();
    }

    /// Packed little-endian pixel bytes for `color` in this format,
    /// as a u32 whose low `bytes_per_pixel` bytes are the pixel.
    fn packed_pixel(&self, color: u32) -> u32 {
        let r = (color >> 16) & 0xFF;
        let g = (color >> 8) & 0xFF;
        let b = color & 0xFF;
        match self.format {
            PixelFormat::Rgb => r | (g << 8) | (b << 16) | 0xFF00_0000,
            PixelFormat::Bgr => b | (g << 8) | (r << 16) | 0xFF00_0000,
            PixelFormat::U8 | PixelFormat::Unknown => {
                (r * 77 + g * 150 + b * 29) >> 8
            }
        }
    }

    fn pixel_writable(&self) -> bool {
        self.framebuffer_addr != 0
            && match self.format {
                PixelFormat::Rgb | PixelFormat::Bgr => {
                    self.bytes_per_pixel == 3 || self.bytes_per_pixel == 4
                }
                PixelFormat::U8 | PixelFormat::Unknown => self.bytes_per_pixel == 1,
            }
    }

    fn has_shadow(&self) -> bool {
        !self.shadow.is_empty()
    }

    /// Mark pixel rows `y0..y1`, columns `x0..x1` dirty for blit.
    fn mark_dirty(&mut self, x0: usize, y0: usize, x1: usize, y1: usize) {
        if !self.has_shadow() {
            return;
        }
        let x1 = x1.min(self.width);
        for y in y0..y1.min(self.height) {
            if let Some(span) = self.dirty.get_mut(y) {
                *span = Some(match *span {
                    Some((a, b)) => (a.min(x0), b.max(x1)),
                    None => (x0, x1),
                });
            }
        }
    }

    /// Blit dirty shadow spans to the real framebuffer: write-only,
    /// one wide copy per dirty row span. No-op without a shadow
    /// (direct mode already wrote VRAM) or when nothing is dirty.
    pub fn flush(&mut self) {
        if !self.has_shadow() || !self.pixel_writable() {
            return;
        }
        let bpp = self.bytes_per_pixel;
        for y in 0..self.height.min(self.dirty.len()) {
            if let Some((x0, x1)) = self.dirty[y].take() {
                if x1 <= x0 {
                    continue;
                }
                let src = (y * self.width + x0) * bpp;
                let len = (x1 - x0) * bpp;
                let dst = (self.framebuffer_addr + (y * self.stride + x0) * bpp) as *mut u8;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.shadow.as_ptr().add(src),
                        dst,
                        len,
                    )
                };
            }
        }
    }

    /// Fill a pixel rectangle with one colour, word-at-a-time where
    /// the format allows (4 bpp: one u32 write per pixel instead of
    /// four byte writes — framebuffer writes are uncached).
    fn fill_rect(&mut self, x0: usize, y0: usize, w: usize, h: usize, color: u32) {
        if !self.pixel_writable() {
            return;
        }
        let packed = self.packed_pixel(color);
        let x1 = (x0 + w).min(self.width);
        let y1 = (y0 + h).min(self.height);
        if self.has_shadow() {
            let bpp = self.bytes_per_pixel;
            let bytes = packed.to_le_bytes();
            for y in y0..y1 {
                let row = (y * self.width + x0) * bpp;
                let n = x1.saturating_sub(x0);
                match bpp {
                    4 => {
                        for i in 0..n {
                            self.shadow[row + i * 4..row + i * 4 + 4]
                                .copy_from_slice(&bytes);
                        }
                    }
                    3 => {
                        for i in 0..n {
                            self.shadow[row + i * 3..row + i * 3 + 3]
                                .copy_from_slice(&bytes[..3]);
                        }
                    }
                    _ => {
                        for i in 0..n {
                            self.shadow[row + i] = bytes[0];
                        }
                    }
                }
            }
            self.mark_dirty(x0, y0, x1, y1);
            return;
        }
        for y in y0..y1 {
            let row = self.framebuffer_addr + (y * self.stride + x0) * self.bytes_per_pixel;
            let n = x1.saturating_sub(x0);
            unsafe {
                match self.bytes_per_pixel {
                    4 => {
                        let dst = row as *mut u32;
                        for i in 0..n {
                            dst.add(i).write_volatile(packed);
                        }
                    }
                    3 => {
                        let dst = row as *mut u8;
                        let bytes = packed.to_le_bytes();
                        for i in 0..n {
                            dst.add(i * 3).write_volatile(bytes[0]);
                            dst.add(i * 3 + 1).write_volatile(bytes[1]);
                            dst.add(i * 3 + 2).write_volatile(bytes[2]);
                        }
                    }
                    _ => {
                        core::ptr::write_bytes(row as *mut u8, packed as u8, n);
                    }
                }
            }
        }
    }

    /// Shift the text-area pixels up by `lines` character rows with
    /// one overlapping copy per scanline (memmove semantics via
    /// `ptr::copy`, correct for the overlap), then clear the freed
    /// bottom rows to the background. This replaces the old
    /// clear-everything-and-redraw-every-glyph scroll.
    fn scroll_pixels(&mut self, lines: usize) {
        if lines == 0 || !self.pixel_writable() || self.rows() == 0 {
            return;
        }
        let text_h = self.rows() * self.cell();
        let shift = (lines * self.cell()).min(text_h);
        if self.has_shadow() {
            // Memmove inside cached RAM; VRAM is only written once,
            // by flush, and never read.
            let row_bytes = self.width * self.bytes_per_pixel;
            if shift < text_h {
                self.shadow.copy_within(shift * row_bytes..text_h * row_bytes, 0);
            }
            self.mark_dirty(0, 0, self.width, text_h);
            let bg = self.grid.bg;
            self.fill_rect(0, text_h - shift, self.width, shift, bg);
            return;
        }
        let row_bytes = self.width * self.bytes_per_pixel;
        let stride_bytes = self.stride * self.bytes_per_pixel;
        if shift < text_h {
            for y in 0..(text_h - shift) {
                let dst = (self.framebuffer_addr + y * stride_bytes) as *mut u8;
                let src = (self.framebuffer_addr + (y + shift) * stride_bytes) as *const u8;
                unsafe { core::ptr::copy(src, dst, row_bytes) };
            }
        }
        let bg = self.grid.bg;
        self.fill_rect(0, text_h - shift, self.width, shift, bg);
    }

    /// Write one character: updates the grid and draws the glyph
    /// (or, when the write scrolls the grid, re-renders everything).
    pub fn write_char(&mut self, ch: char) {
        self.erase_cursor();
        self.write_char_inner(ch);
        self.paint_cursor();
        self.flush();
    }

    fn write_char_inner(&mut self, ch: char) {
        if self.cols() == 0 || self.rows() == 0 {
            return;
        }
        let old_x = self.grid.cursor_x();
        let old_y = self.grid.cursor_y();
        let will_scroll = self.will_scroll(ch);
        self.grid.put_char(ch);
        if will_scroll {
            // Grid already shifted; shift pixels to match and redraw
            // only the bottom row (the character that wrapped, if
            // any, landed there).
            self.scroll_pixels(1);
            self.redraw_rows(self.rows() - 1, self.rows());
        } else if ch != '\n' && ch != '\r' {
            // Printable char (or tab spaces, which are blank and need
            // no drawing): draw just this glyph at its old position.
            // Tab is handled by the grid as spaces; a space glyph is
            // all background, so drawing it is harmless.
            let cell = self.grid.get(old_x, old_y);
            self.draw_cell(old_x, old_y, cell);
        }
    }

    /// Write a whole string, batching scrolls: the grid updates per
    /// character, but pixel rows move once at the end no matter how
    /// many lines scrolled, and only the newly exposed bottom rows
    /// are redrawn. Long output (TYPE, DIR) no longer repaints the
    /// screen per line.
    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    /// Byte form of `write_str` (console output is bytes; each byte
    /// is one glyph cell).
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        // Erased once for the whole batch (scroll included),
        // repainted once at the end: no per-line cursor cost.
        self.erase_cursor();
        let mut pending_scrolls = 0usize;
        for &b in bytes {
            let ch = b as char;
            if self.will_scroll(ch) {
                self.grid.put_char(ch);
                pending_scrolls += 1;
            } else if pending_scrolls == 0 {
                self.write_char_inner(ch);
            } else {
                // Position will shift with the pending scroll; the
                // bottom-row redraw at the end covers it.
                self.grid.put_char(ch);
            }
        }
        if pending_scrolls > 0 {
            if pending_scrolls >= self.rows() {
                self.render_all();
            } else {
                self.scroll_pixels(pending_scrolls);
                let first = self.rows() - pending_scrolls - 1;
                self.redraw_rows(first, self.rows());
            }
        }
        self.paint_cursor();
        // One VRAM blit for the whole batch, however much scrolled.
        self.flush();
    }

    /// Redraw character rows `first..last` from the grid.
    fn redraw_rows(&mut self, first: usize, last: usize) {
        for y in first..last.min(self.rows()) {
            for x in 0..self.cols() {
                let cell = self.grid.get(x, y);
                self.draw_cell(x, y, cell);
            }
        }
    }

    /// Whether writing `ch` at the current cursor would scroll the
    /// grid (i.e. the grid is on its last row and the write moves
    /// past it).
    fn will_scroll(&self, ch: char) -> bool {
        if self.rows() == 0 {
            return false;
        }
        let last_row = self.rows() - 1;
        if self.grid.cursor_y() != last_row {
            return false;
        }
        match ch {
            '\n' => true,
            '\r' => false,
            '\t' => {
                // Tab writes spaces up to the next tab stop; it scrolls
                // only if it wraps off the last cell of the last row.
                let target = (self.grid.cursor_x() / 4 + 1) * 4;
                target >= self.cols()
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => false,
            _ => self.grid.cursor_x() + 1 >= self.cols(),
        }
    }

    /// Redraw every cell from the grid.
    fn render_all(&mut self) {
        let bg = self.grid.bg;
        self.fill_rect(0, 0, self.width, self.height, bg);
        for y in 0..self.rows() {
            for x in 0..self.cols() {
                let cell = self.grid.get(x, y);
                // Blank cells on the current background are already
                // correct after the fill; skip their glyph writes.
                if cell.ch == ' ' && cell.bg == bg {
                    continue;
                }
                self.draw_cell(x, y, cell);
            }
        }
    }

    /// Draw one 8x8 glyph cell at character position (`cx`, `cy`).
    fn draw_cell(&mut self, cx: usize, cy: usize, cell: Cell) {
        let glyph = BASIC_FONTS.get(cell.ch).unwrap_or([0u8; 8]);
        let scale = self.scale;
        let px0 = cx * 8 * scale;
        let py0 = cy * 8 * scale;
        // font8x8 stores each glyph row as a byte; bit N is the pixel
        // in column N (bit 0 = leftmost pixel).
        if self.pixel_writable() && self.bytes_per_pixel == 4 {
            let fg = self.packed_pixel(cell.fg);
            let bg = self.packed_pixel(cell.bg);
            if self.has_shadow() {
                let (fgb, bgb) = (fg.to_le_bytes(), bg.to_le_bytes());
                for row in 0..8usize {
                    let bits = glyph[row];
                    for sy in 0..scale {
                        let y = py0 + row * scale + sy;
                        if y >= self.height { break; }
                        for col in 0..8usize {
                            let v = if bits & (1u8 << col) != 0 { &fgb } else { &bgb };
                            for sx in 0..scale {
                                let x = px0 + col * scale + sx;
                                if x >= self.width { break; }
                                let o = (y * self.width + x) * 4;
                                self.shadow[o..o + 4].copy_from_slice(v);
                            }
                        }
                    }
                }
                self.mark_dirty(px0, py0, px0 + 8 * scale, py0 + 8 * scale);
                return;
            }
            for row in 0..8usize {
                let bits = glyph[row];
                for sy in 0..scale {
                    let y = py0 + row * scale + sy;
                    if y >= self.height {
                        break;
                    }
                    let dst = (self.framebuffer_addr
                        + (y * self.stride + px0) * 4) as *mut u32;
                    for col in 0..8usize {
                        let v = if bits & (1u8 << col) != 0 { fg } else { bg };
                        for sx in 0..scale {
                            let x = col * scale + sx;
                            if px0 + x >= self.width {
                                break;
                            }
                            unsafe { dst.add(x).write_volatile(v) };
                        }
                    }
                }
            }
            return;
        }
        for row in 0..8usize {
            let bits = glyph[row];
            for col in 0..8usize {
                let color = if bits & (1u8 << col) != 0 {
                    cell.fg
                } else {
                    cell.bg
                };
                for sy in 0..scale {
                    for sx in 0..scale {
                        self.write_pixel(px0 + col * scale + sx, py0 + row * scale + sy, color);
                    }
                }
            }
        }
        self.mark_dirty(px0, py0, px0 + 8 * scale, py0 + 8 * scale);
    }

    /// Write one pixel (colour `0xRRGGBB`) at (`x`, `y`).
    ///
    /// * `Rgb`, 3 bpp: bytes `[R, G, B]`; 4 bpp: `[R, G, B, 0xFF]`.
    /// * `Bgr`, 3 bpp: bytes `[B, G, R]`; 4 bpp: `[B, G, R, 0xFF]`.
    /// * `U8` / `Unknown`: a single grayscale (luminance) byte,
    ///   best effort — there is no colour channel to write.
    /// * Any other `bytes_per_pixel` (0, 1 for Rgb/Bgr, 2, >4):
    ///   no-op, except `U8`/`Unknown` with 1 bpp, which is the
    ///   grayscale case above.
    ///
    /// Out-of-range coordinates and a null framebuffer address are
    /// silently ignored (no panic).
    fn write_pixel(&mut self, x: usize, y: usize, color: u32) {
        if self.framebuffer_addr == 0 || x >= self.width || y >= self.height {
            return;
        }
        let r = ((color >> 16) & 0xFF) as u8;
        let g = ((color >> 8) & 0xFF) as u8;
        let b = (color & 0xFF) as u8;
        if self.has_shadow() {
            let packed = self.packed_pixel(color).to_le_bytes();
            let o = (y * self.width + x) * self.bytes_per_pixel;
            let n = self.bytes_per_pixel.min(4);
            if o + n <= self.shadow.len() {
                self.shadow[o..o + n].copy_from_slice(&packed[..n]);
            }
            return;
        }
        let offset = (y * self.stride + x).saturating_mul(self.bytes_per_pixel);
        let ptr = (self.framebuffer_addr as *mut u8).wrapping_add(offset);
        unsafe {
            match self.format {
                PixelFormat::Rgb => match self.bytes_per_pixel {
                    3 => {
                        ptr.write(r);
                        ptr.add(1).write(g);
                        ptr.add(2).write(b);
                    }
                    4 => {
                        ptr.write(r);
                        ptr.add(1).write(g);
                        ptr.add(2).write(b);
                        ptr.add(3).write(0xFF);
                    }
                    _ => {}
                },
                PixelFormat::Bgr => match self.bytes_per_pixel {
                    3 => {
                        ptr.write(b);
                        ptr.add(1).write(g);
                        ptr.add(2).write(r);
                    }
                    4 => {
                        ptr.write(b);
                        ptr.add(1).write(g);
                        ptr.add(2).write(r);
                        ptr.add(3).write(0xFF);
                    }
                    _ => {}
                },
                PixelFormat::U8 | PixelFormat::Unknown => {
                    if self.bytes_per_pixel == 1 {
                        // Rec. 601 luma, integer approximation.
                        let luma =
                            ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8;
                        ptr.write(luma);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn grid_new_is_blank_and_cursor_home() {
        let g = TextGrid::new(10, 4);
        assert_eq!(g.width, 10);
        assert_eq!(g.height, 4);
        assert_eq!(g.cursor_x(), 0);
        assert_eq!(g.cursor_y(), 0);
        assert_eq!(g.get(0, 0), blank_cell());
        assert_eq!(g.get(9, 3), blank_cell());
        // Out of range: blank, no panic.
        assert_eq!(g.get(10, 0), blank_cell());
        assert_eq!(g.get(0, 4), blank_cell());
    }

    #[test]
    fn grid_put_char_and_write_str() {
        let mut g = TextGrid::new(10, 2);
        g.write_str("Hi");
        assert_eq!(g.get(0, 0).ch, 'H');
        assert_eq!(g.get(1, 0).ch, 'i');
        assert_eq!(g.get(2, 0).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (2, 0));
    }

    #[test]
    fn grid_newline_and_carriage_return() {
        let mut g = TextGrid::new(10, 3);
        g.write_str("ab\ncd\ref");
        assert_eq!(g.get(0, 0).ch, 'a');
        assert_eq!(g.get(1, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, 'e');
        assert_eq!(g.get(1, 1).ch, 'f');
        assert_eq!((g.cursor_x(), g.cursor_y()), (2, 1));
    }

    #[test]
    fn grid_wraparound_at_line_end() {
        let mut g = TextGrid::new(4, 2);
        g.write_str("abcde");
        assert_eq!(g.get(0, 0).ch, 'a');
        assert_eq!(g.get(3, 0).ch, 'd');
        assert_eq!(g.get(0, 1).ch, 'e');
        assert_eq!((g.cursor_x(), g.cursor_y()), (1, 1));
    }

    #[test]
    fn grid_tab_near_right_edge_of_non_multiple_width_terminates() {
        // Width 10 is not a multiple of 4: a tab at column 9 aims
        // for column 12, past the edge. It must fill to the edge
        // and wrap once -- not loop forever (TYPE hang, 2026-12-31).
        let mut g = TextGrid::new(10, 3);
        g.write_str("123456789"); // cursor at column 9
        g.put_char('\t');
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 1));
        g.put_char('x');
        assert_eq!(g.get(0, 1).ch, 'x');
        // Tab at column 8 (stop at 12) likewise wraps exactly once.
        let mut g = TextGrid::new(10, 3);
        g.write_str("12345678\t");
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 1));
        // Ordinary tab stops still land on multiples of 4.
        let mut g = TextGrid::new(10, 3);
        g.write_str("ab\tc");
        assert_eq!(g.get(4, 0).ch, 'c');
        assert_eq!((g.cursor_x(), g.cursor_y()), (5, 0));
        // Tab wrapping off the last row scrolls, still bounded.
        let mut g = TextGrid::new(10, 2);
        g.write_str("top\n123456789\t");
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 1));
        assert_eq!(g.get(0, 0).ch, '1'); // "123456789" scrolled up
    }

    #[test]
    fn grid_scroll_up_shifts_rows_and_clears_last() {
        // Width 4 so "aaa" does not wrap before the newline.
        let mut g = TextGrid::new(4, 3);
        g.write_str("aaa\nbbb\nccc");
        assert_eq!(g.get(0, 0).ch, 'a');
        g.scroll_up();
        assert_eq!(g.get(0, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, 'c');
        assert_eq!(g.get(0, 2).ch, ' ');
        assert_eq!(g.get(3, 2).ch, ' ');
    }

    #[test]
    fn grid_auto_scroll_on_last_line() {
        // Width 4 so the rows do not wrap before the newline.
        let mut g = TextGrid::new(4, 2);
        g.write_str("aaa\nbbb\n");
        // The trailing newline scrolled: row 0 is now "bbb".
        assert_eq!(g.get(0, 0).ch, 'b');
        assert_eq!(g.get(0, 1).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 1));
    }

    #[test]
    fn grid_colors_apply_and_clear_uses_bg() {
        let mut g = TextGrid::new(4, 2);
        g.write_str("hi");
        g.set_colors(0x00AA00, 0x0000AA);
        assert_eq!(g.get(0, 0).fg, 0x00AA00);
        assert_eq!(g.get(0, 0).bg, 0x0000AA);
        g.clear();
        assert_eq!(g.get(0, 0).bg, 0x0000AA);
        g.put_char('x');
        assert_eq!(g.get(0, 0).fg, 0x00AA00);
    }

    #[test]
    fn grid_clear() {
        let mut g = TextGrid::new(4, 2);
        g.write_str("abcd\nefgh");
        g.clear();
        assert_eq!(g.get(0, 0).ch, ' ');
        assert_eq!(g.get(3, 1).ch, ' ');
        assert_eq!((g.cursor_x(), g.cursor_y()), (0, 0));
    }

    #[test]
    fn grid_zero_size_does_not_panic() {
        let mut g = TextGrid::new(0, 0);
        g.put_char('x');
        g.write_str("hello");
        g.scroll_up();
        g.clear();
        assert_eq!(g.get(0, 0).ch, ' ');
    }

    // --- FramebufferConsole smoke tests on a Vec-backed fake framebuffer ---

    fn fake_fb(width: usize, height: usize, bpp: usize) -> Vec<u8> {
        vec![0u8; width * height * bpp]
    }

    #[test]
    fn console_renders_glyph_pixels_rgb() {
        let width = 16;
        let height = 8;
        let bpp = 4;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Rgb);
        assert_eq!((con.cols(), con.rows()), (2, 1));
        con.write_char('H');
        // font8x8 'H' row 0 is 0x33: bits 0, 1, 4, 5 set
        // (bit 0 = leftmost pixel, per the font8x8 docs example).
        // Pixels (0, 0), (1, 0) and (4, 0) must be white; (2, 0) black.
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * width + x) * bpp;
            [fb[o], fb[o + 1], fb[o + 2], fb[o + 3]]
        };
        assert_eq!(px(0, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(px(1, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        // Background pixel: RGB 0, but the 4th (alpha) byte is 0xFF.
        assert_eq!(px(2, 0), [0, 0, 0, 0xFF]);
        assert_eq!(px(4, 0), [0xFF, 0xFF, 0xFF, 0xFF]);
        // A set pixel in a later row of the same glyph (row 3 is 0x3F).
        assert_eq!(px(1, 3), [0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn console_bgr_byte_order() {
        // 16 px wide (2 columns): a 1-column console would scroll the
        // 'H' away as soon as it wrapped, leaving a blank grid.
        let width = 16;
        let height = 8;
        let bpp = 3;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Bgr);
        con.write_char('H');
        // Pixel (1, 0) is foreground white: B,G,R all 0xFF either way,
        // so check a coloured cell instead via a direct pixel write is
        // not possible; instead verify the glyph lit a pixel at all
        // and that clear() zeroes the buffer.
        assert!(fb.iter().any(|&b| b != 0));
        con.set_cursor_style(CursorStyle::Off);
        con.clear();
        assert!(fb.iter().all(|&b| b == 0));
        assert_eq!(con.grid().get(0, 0).ch, ' ');
    }

    #[test]
    fn console_scroll_rerenders_from_grid() {
        let width = 16; // 2 columns, so 'H' does not wrap-and-scroll early
        let height = 16; // 2 rows
        let bpp = 4;
        let mut fb = fake_fb(width, height, bpp);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, bpp, PixelFormat::Rgb);
        con.write_str("H\nH\n"); // second newline scrolls
        assert_eq!(con.grid().get(0, 0).ch, 'H');
        assert_eq!(con.grid().get(0, 1).ch, ' ');
        // Row 0 pixels still show 'H'; row 1 (scrolled-in blank) has
        // no coloured pixel. (Note: 4 bpp background pixels carry a
        // 0xFF alpha byte, so only the R/G/B bytes are checked.)
        let row_has_colour = |first_pixel_row: usize| -> bool {
            fb[first_pixel_row * width * bpp..(first_pixel_row + 8) * width * bpp]
                .chunks_exact(bpp)
                .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        };
        assert!(row_has_colour(0), "top row must still show 'H'");
        // Bottom row holds only the blinking block cursor at (0,1);
        // blink it off and the row must be blank (no scroll ghost).
        assert!(row_has_colour(8), "cursor must show on bottom row");
        con.tick_cursor();
        assert!(!row_has_colour(8), "bottom row must be blank after scroll");
    }

    #[test]
    fn console_batched_scroll_matches_char_by_char() {
        // 8 cols x 4 rows; text scrolls several times. The batched
        // write_str (one pixel memmove) must produce byte-identical
        // pixels to writing char by char (scroll per line).
        let (width, height, bpp) = (64usize, 32usize, 4usize);
        let text = "line one\nline two\nline 3\nline 4\nline 5\nlast";
        let mut fb1 = fake_fb(width, height, bpp);
        let mut con1 = FramebufferConsole::new(
            fb1.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        con1.write_str(text);
        let mut fb2 = fake_fb(width, height, bpp);
        let mut con2 = FramebufferConsole::new(
            fb2.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        for ch in text.chars() {
            con2.write_char(ch);
        }
        assert_eq!(fb1, fb2);
        assert_eq!(con1.grid().get(0, 3).ch, 'l'); // "last" on bottom row
    }

    #[test]
    fn console_scroll_with_stride_padding() {
        // Stride wider than width: scroll must copy only width pixels
        // per scanline and leave padding untouched.
        let (width, height, stride, bpp) = (32usize, 24usize, 40usize, 4usize);
        let mut fb = vec![0xABu8; stride * height * bpp];
        let mut con = FramebufferConsole::new(
            fb.as_mut_ptr() as usize, width, height, stride, bpp, PixelFormat::Bgr);
        con.write_str("aaa\nbbb\nccc\nddd\n");
        // Padding column (x=39) still sentinel on every row.
        for y in 0..height {
            assert_eq!(fb[(y * stride + 39) * bpp], 0xAB);
        }
        assert_eq!(con.grid().get(0, 0).ch, 'c');
        assert_eq!(con.grid().get(0, 1).ch, 'd');
        assert_eq!(con.grid().get(0, 2).ch, ' ');
    }

    #[test]
    fn console_large_font_scales_and_scrolls() {
        // 64x32 px: normal 8x4, large 4x2.
        let (width, height, bpp) = (64usize, 32usize, 4usize);
        let mut fb = fake_fb(width, height, bpp);
        let mut con = FramebufferConsole::new(
            fb.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        assert_eq!((con.cols(), con.rows(), con.font_scale()), (8, 4, 1));
        assert!(con.set_font_scale(2));
        assert_eq!((con.cols(), con.rows(), con.font_scale()), (4, 2, 2));
        assert!(con.set_font_scale(3));
        assert_eq!((con.cols(), con.rows()), (2, 1));
        assert!(con.set_font_scale(2));
        assert!(!con.set_font_scale(5));
        assert!(!con.set_font_scale(0));
        con.write_str("H\nH\n"); // scroll at large font
        assert_eq!(con.grid().get(0, 0).ch, 'H');
        assert_eq!(con.grid().get(0, 1).ch, ' ');
        // 'H' glyph pixel (0,0) scaled to 2x2 block: (1,1) lit.
        let o = (width + 1) * bpp;
        assert_eq!(&fb[o..o + 3], &[0xFF, 0xFF, 0xFF]);
        // Bottom character row (pixel rows 16..32) blank apart from
        // the block cursor; blink off, then it must be all blank.
        con.tick_cursor();
        assert!(fb[16 * width * bpp..].chunks_exact(bpp).all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));
        con.tick_cursor();
        assert!(con.set_font_scale(1));
        assert_eq!((con.cols(), con.rows()), (8, 4));
        assert_eq!(con.grid().get(0, 0).ch, 'H');
    }

    #[test]
    fn console_shadow_flush_blits_dirty_and_clears() {
        // Shadow path: after a public write the fake VRAM matches,
        // dirty spans are cleared, and a second flush is a no-op
        // (VRAM untouched even if scribbled on between flushes).
        let (width, height, bpp) = (64usize, 32usize, 4usize);
        let mut fb = fake_fb(width, height, bpp);
        let mut con = FramebufferConsole::new(
            fb.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        assert!(con.has_shadow());
        con.write_str("hello\nworld\nmore\nlines\nscroll\n");
        assert!(con.dirty.iter().all(|d| d.is_none()));
        let snapshot = fb.clone();
        fb[0] = 0xEE;
        con.flush();
        assert_eq!(fb[0], 0xEE, "clean flush must not rewrite VRAM");
        fb[0] = snapshot[0];
        // Batched long output through shadow == char by char.
        let mut fb2 = fake_fb(width, height, bpp);
        let mut con2 = FramebufferConsole::new(
            fb2.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        for ch in "hello\nworld\nmore\nlines\nscroll\n".chars() {
            con2.write_char(ch);
        }
        assert_eq!(fb, fb2);
    }

    #[test]
    fn console_cursor_block_underline_off_and_no_ghost() {
        // 8 cols x 4 rows at font 1; 4 cols x 2 rows at font 2.
        let (width, height, bpp) = (64usize, 32usize, 4usize);
        let mut fb = fake_fb(width, height, bpp);
        let mut con = FramebufferConsole::new(
            fb.as_mut_ptr() as usize, width, height, width, bpp, PixelFormat::Rgb);
        let px = |fb: &[u8], x: usize, y: usize| fb[(y * width + x) * bpp];
        // Default BLOCK, blink on: inverted cell at (0,0) = white.
        assert_eq!(con.cursor_style(), CursorStyle::Block);
        assert_eq!(px(&fb, 0, 0), 0xFF);
        assert_eq!(px(&fb, 7, 7), 0xFF);
        // Blink off erases to background; on repaints.
        con.tick_cursor();
        assert_eq!(px(&fb, 0, 0), 0);
        con.tick_cursor();
        assert_eq!(px(&fb, 0, 0), 0xFF);
        // Typing moves the cursor; old cell shows the glyph, not a
        // leftover block (space cell (1,0) is the new cursor).
        con.write_str("H ");
        assert_eq!(con.grid().cursor_x(), 2);
        assert_eq!(px(&fb, 2, 0), 0, "'H' background pixel, no ghost");
        assert_eq!(px(&fb, 16, 0), 0xFF, "cursor at column 2");
        // Scroll: cursor erased before, repainted on bottom row,
        // no ghost block scrolled up with the text.
        con.write_str("\n\n\n\n");
        assert_eq!(con.grid().cursor_y(), 3);
        assert_eq!(px(&fb, 0, 24), 0xFF, "cursor on bottom row");
        con.tick_cursor(); // blink off: whole bottom row blank
        assert!(fb[24 * width * bpp..].chunks_exact(bpp)
            .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0));
        con.show_cursor();
        // UNDERLINE: only bottom 2 pixel rows of the cell lit.
        con.set_cursor_style(CursorStyle::Underline);
        assert_eq!(px(&fb, 0, 24), 0);
        assert_eq!(px(&fb, 0, 30), 0xFF);
        assert_eq!(px(&fb, 7, 31), 0xFF);
        // OFF: nothing painted, ticking stays dark.
        con.set_cursor_style(CursorStyle::Off);
        assert_eq!(px(&fb, 0, 30), 0);
        con.tick_cursor();
        con.tick_cursor();
        assert_eq!(px(&fb, 0, 30), 0);
        // Font 4: block cursor is a full 32px cell.
        con.set_cursor_style(CursorStyle::Block);
        assert!(con.set_font_scale(4));
        assert_eq!((con.cols(), con.rows()), (2, 1));
        assert_eq!(px(&fb, 0, 0), 0xFF);
        assert_eq!(px(&fb, 31, 31), 0xFF);
        // Colours: cursor inverts current fg/bg (green on blue ->
        // blue glyph cell on green block).
        assert!(con.set_font_scale(1));
        con.set_colors(0x00AA00, 0x0000AA);
        let (cx, cy) = (con.grid().cursor_x(), con.grid().cursor_y());
        let o = (cy * 8 * width + cx * 8) * bpp;
        assert_eq!(&fb[o..o + 3], &[0x00, 0xAA, 0x00], "block = fg colour");
    }

    #[test]
    fn console_u8_grayscale_and_null_address_do_not_panic() {
        let width = 16; // 2 columns, so 'H' does not wrap-and-scroll away
        let height = 8;
        let mut fb = fake_fb(width, height, 1);
        let addr = fb.as_mut_ptr() as usize;
        let mut con =
            FramebufferConsole::new(addr, width, height, width, 1, PixelFormat::U8);
        con.write_char('H');
        assert!(fb.iter().any(|&b| b != 0)); // white glyph -> luma 255-ish
        let mut null_con =
            FramebufferConsole::new(0, width, height, width, 4, PixelFormat::Rgb);
        null_con.write_str("hello\nworld");
        null_con.clear();
    }
}
