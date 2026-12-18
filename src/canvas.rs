//! 1-bit thermal receipt bitmap canvas and PNG encoder.

use crate::font::{draw_box_char, glyph_8x16, is_box_drawing};
use crate::state::RasterBand;
use qrcode::{EcLevel, QrCode};

/// Maximum canvas height in dots (~2.5 meters at 203 DPI) to guard against malformed inputs.
const MAX_CANVAS_HEIGHT: usize = 20_000;
const TOP_MARGIN: usize = 20;
const BOTTOM_MARGIN: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextStyle {
    pub font_b: bool,
    pub scale_w: u8,
    pub scale_h: u8,
    pub bold: bool,
    pub underline: u8,
    pub reverse: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font_b: false,
            scale_w: 1,
            scale_h: 1,
            bold: false,
            underline: 0,
            reverse: false,
        }
    }
}

impl TextStyle {
    pub fn cell_width(self) -> usize {
        let base = if self.font_b { 9 } else { 12 };
        base * (self.scale_w.clamp(1, 8) as usize)
    }

    pub fn cell_height(self) -> usize {
        let base = if self.font_b { 17 } else { 24 };
        base * (self.scale_h.clamp(1, 8) as usize)
    }
}

/// A dynamically growing monochrome thermal paper canvas.
pub struct ThermalCanvas {
    pub width: usize,
    pub height: usize,
    /// `0` = white paper, `1` = dark thermal ink.
    pixels: Vec<u8>,
    pub cursor_y: usize,
    max_drawn_y: usize,
    ink_count: usize,
    pub bands: Vec<RasterBand>,
}

impl ThermalCanvas {
    pub fn new(width: usize) -> Self {
        let width = width.clamp(128, 1280);
        Self {
            width,
            height: TOP_MARGIN,
            pixels: vec![0; width * TOP_MARGIN],
            cursor_y: TOP_MARGIN,
            max_drawn_y: TOP_MARGIN,
            ink_count: 0,
            bands: Vec::new(),
        }
    }

    /// Record a discrete raster band (`GS v 0`, `GS 8 L`, `ESC *`, etc.) for UI visualization.
    pub fn record_band(
        &mut self,
        y: usize,
        width: usize,
        height: usize,
        bytes: usize,
        command: impl Into<String>,
    ) {
        if height == 0 || width == 0 {
            return;
        }
        let index = self.bands.len() + 1;
        self.bands.push(RasterBand {
            index,
            y: y as u32,
            height: height as u32,
            width: width.min(self.width) as u32,
            bytes,
            command: command.into(),
        });
    }

    /// Merge contiguous single-scanline raster rows (such as Star Graphic `'b'`) into bands.
    pub fn record_scanline_band(&mut self, y: usize, width: usize, bytes: usize, command: &str) {
        let y_u32 = y as u32;
        let w_u32 = width.min(self.width) as u32;
        if let Some(last) = self.bands.last_mut() {
            if last.command == command && last.y + last.height == y_u32 {
                last.height += 1;
                last.width = last.width.max(w_u32);
                last.bytes += bytes;
                return;
            }
        }
        self.record_band(y, width, 1, bytes, command);
    }

    pub fn ensure_height(&mut self, needed_y: usize) {
        let target = needed_y.min(MAX_CANVAS_HEIGHT);
        if target > self.height {
            self.pixels.resize(self.width * target, 0);
            self.height = target;
        }
    }

    #[inline]
    pub fn set_pixel(&mut self, x: usize, y: usize, dark: bool) {
        if x >= self.width || y >= MAX_CANVAS_HEIGHT {
            return;
        }
        if y >= self.height {
            self.ensure_height(y + 1);
        }
        let idx = y * self.width + x;
        let prev = self.pixels[idx];
        let next = u8::from(dark);
        if prev != next {
            self.pixels[idx] = next;
            if dark {
                self.ink_count += 1;
            } else {
                self.ink_count = self.ink_count.saturating_sub(1);
            }
        }
        if dark && y + 1 > self.max_drawn_y {
            self.max_drawn_y = y + 1;
        }
    }

    #[inline]
    pub fn get_pixel(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.pixels[y * self.width + x] != 0
    }

    pub fn ink_pixels(&self) -> usize {
        self.ink_count
    }

    pub fn has_ink(&self) -> bool {
        self.ink_count > 0
    }

    pub fn advance_y(&mut self, dots: usize) {
        self.cursor_y = (self.cursor_y + dots).min(MAX_CANVAS_HEIGHT);
        self.ensure_height(self.cursor_y);
    }

    /// Draw a single character glyph at `(dst_x, dst_y)` with the given `TextStyle`.
    pub fn draw_char(&mut self, dst_x: usize, dst_y: usize, c: char, style: TextStyle) {
        let sw = style.scale_w.clamp(1, 8) as usize;
        let sh = style.scale_h.clamp(1, 8) as usize;
        let cell_w = style.cell_width();
        let cell_h = style.cell_height();

        if dst_y + cell_h > self.height {
            self.ensure_height(dst_y + cell_h);
        }

        if style.reverse {
            for dy in 0..cell_h {
                for dx in 0..cell_w {
                    self.set_pixel(dst_x + dx, dst_y + dy, true);
                }
            }
        }

        let ink = !style.reverse;

        if is_box_drawing(c) {
            draw_box_char(c, cell_w, cell_h, |lx, ly| {
                self.set_pixel(dst_x + lx, dst_y + ly, ink);
            });
        } else {
            let bitmap = glyph_8x16(c);
            let (gw, gh, pad_x, pad_y) = if style.font_b {
                (8usize, 16usize, 0usize, 1usize)
            } else {
                // Font A: map 8x16 cleanly onto 10x20 inside 12x24 cell (1px left, 2px top)
                (10usize, 20usize, 1usize, 2usize)
            };

            let scaled_gw = gw * sw;
            let scaled_gh = gh * sh;
            let ox = dst_x + pad_x * sw;
            let oy = dst_y + pad_y * sh;

            for py in 0..scaled_gh {
                let src_y = (py * 16) / scaled_gh;
                let row = bitmap[src_y];
                if row == 0 {
                    continue;
                }
                for px in 0..scaled_gw {
                    let src_x = (px * 8) / scaled_gw;
                    let bit = (row & (0x80 >> src_x)) != 0;
                    if bit {
                        self.set_pixel(ox + px, oy + py, ink);
                        if style.bold {
                            for b in 1..=sw {
                                self.set_pixel(ox + px + b, oy + py, ink);
                            }
                        }
                    }
                }
            }
        }

        if style.underline > 0 {
            let thickness = (style.underline.min(2) as usize) * sh;
            let start_y = dst_y + cell_h.saturating_sub(thickness + sh.min(2));
            for dy in 0..thickness {
                for dx in 0..cell_w {
                    self.set_pixel(dst_x + dx, start_y + dy, ink);
                }
            }
        }
    }

    /// Blit a 1-bit MSB-first monochrome raster image onto the canvas at `(dst_x, dst_y)`.
    #[allow(clippy::too_many_arguments)]
    pub fn blit_raster(
        &mut self,
        dst_x: usize,
        dst_y: usize,
        width_px: usize,
        height_px: usize,
        bytes_per_row: usize,
        data: &[u8],
        scale_x: usize,
        scale_y: usize,
    ) {
        let sx = scale_x.clamp(1, 4);
        let sy = scale_y.clamp(1, 4);
        let out_h = height_px.saturating_mul(sy);
        self.ensure_height(dst_y.saturating_add(out_h));

        for row in 0..height_px {
            let row_start = row * bytes_per_row;
            if row_start >= data.len() {
                break;
            }
            for x in 0..width_px {
                let byte_idx = row_start + (x / 8);
                if byte_idx >= data.len() {
                    break;
                }
                let bit = (data[byte_idx] & (0x80 >> (x % 8))) != 0;
                if bit {
                    let bx = dst_x + x * sx;
                    let by = dst_y + row * sy;
                    for dy in 0..sy {
                        for dx in 0..sx {
                            self.set_pixel(bx + dx, by + dy, true);
                        }
                    }
                }
            }
        }
    }

    /// Blit a column-major bit image (`ESC *` 8-dot or 24-dot vertical strips).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_column_image(
        &mut self,
        dst_x: usize,
        dst_y: usize,
        cols: usize,
        dots_tall: usize,
        data: &[u8],
        scale_x: usize,
        scale_y: usize,
    ) {
        let bytes_per_col = dots_tall / 8;
        let sx = scale_x.clamp(1, 4);
        let sy = scale_y.clamp(1, 4);
        self.ensure_height(dst_y + dots_tall * sy);

        for col in 0..cols {
            let col_start = col * bytes_per_col;
            for b in 0..bytes_per_col {
                if col_start + b >= data.len() {
                    break;
                }
                let byte = data[col_start + b];
                if byte == 0 {
                    continue;
                }
                for bit in 0..8 {
                    if (byte & (0x80 >> bit)) != 0 {
                        let y = b * 8 + bit;
                        let bx = dst_x + col * sx;
                        let by = dst_y + y * sy;
                        for dy in 0..sy {
                            for dx in 0..sx {
                                self.set_pixel(bx + dx, by + dy, true);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Render a QR code directly onto the canvas and advance `cursor_y`.
    pub fn draw_qr(
        &mut self,
        payload: &[u8],
        module_size: u8,
        ecc: EcLevel,
        align: Alignment,
        area_left: usize,
        area_width: usize,
    ) -> Result<(usize, usize), String> {
        let code = QrCode::with_error_correction_level(payload, ecc)
            .map_err(|e| format!("QR encode error: {e}"))?;
        let modules = code.width();
        let quiet = 2usize;
        let cell = (module_size.clamp(1, 16)) as usize;
        let total_w = (modules + quiet * 2) * cell;
        let total_h = total_w;

        let usable_w = area_width.min(self.width.saturating_sub(area_left));
        let dst_x = match align {
            Alignment::Left => area_left,
            Alignment::Center => area_left + usable_w.saturating_sub(total_w) / 2,
            Alignment::Right => area_left + usable_w.saturating_sub(total_w),
        };
        let dst_y = self.cursor_y;
        self.ensure_height(dst_y + total_h);

        let colors = code.to_colors();
        for my in 0..modules {
            for mx in 0..modules {
                if colors[my * modules + mx] == qrcode::Color::Dark {
                    let bx = dst_x + (mx + quiet) * cell;
                    let by = dst_y + (my + quiet) * cell;
                    for dy in 0..cell {
                        for dx in 0..cell {
                            self.set_pixel(bx + dx, by + dy, true);
                        }
                    }
                }
            }
        }
        self.advance_y(total_h + 8);
        Ok((total_w, total_h))
    }

    /// Final receipt dimensions (width, cropped height including bottom margin).
    pub fn final_dimensions(&self) -> (u32, u32) {
        let content_h = self.max_drawn_y.max(self.cursor_y.min(self.max_drawn_y + 72));
        let h = (content_h + BOTTOM_MARGIN).max(80).min(MAX_CANVAS_HEIGHT);
        (self.width as u32, h as u32)
    }

    /// Encode the canvas as a crisp 8-bit grayscale PNG.
    pub fn to_png(&self) -> (Vec<u8>, u32, u32) {
        let (w, h) = self.final_dimensions();
        let wu = w as usize;
        let hu = h as usize;

        let mut buf = Vec::with_capacity(wu * hu / 8 + 1024);
        {
            let mut encoder = png::Encoder::new(&mut buf, w, h);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header().expect("PNG header write failed");

            let mut row_buf = vec![255u8; wu * hu];
            let copy_rows = hu.min(self.height);
            for y in 0..copy_rows {
                let src_row = &self.pixels[y * self.width..(y + 1) * self.width];
                let dst_row = &mut row_buf[y * wu..(y + 1) * wu];
                for x in 0..wu {
                    if src_row[x] != 0 {
                        dst_row[x] = 0x14; // deep thermal charcoal
                    } else {
                        dst_row[x] = 0xFF; // crisp white thermal paper
                    }
                }
            }
            writer
                .write_image_data(&row_buf)
                .expect("PNG image write failed");
        }
        (buf, w, h)
    }
}

/// A line buffer helper for ESC/POS and Star Line text layout (supports mixed styles,
/// absolute/relative X positioning, word/character wrap, and left/center/right alignment).
#[derive(Debug, Clone)]
pub struct StyledChar {
    pub ch: char,
    pub style: TextStyle,
    /// Optional explicit X offset relative to the print area left margin.
    pub explicit_x: Option<usize>,
}

pub struct LineBuffer {
    items: Vec<StyledChar>,
    cursor_x: usize,
    has_explicit_pos: bool,
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LineBuffer {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            cursor_x: 0,
            has_explicit_pos: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn set_x(&mut self, x: usize) {
        self.cursor_x = x;
        self.has_explicit_pos = true;
    }

    pub fn move_x(&mut self, delta: isize) {
        let next = (self.cursor_x as isize + delta).max(0) as usize;
        self.cursor_x = next;
        self.has_explicit_pos = true;
    }

    pub fn push(&mut self, ch: char, style: TextStyle) {
        let cw = style.cell_width();
        let explicit_x = if self.has_explicit_pos {
            Some(self.cursor_x)
        } else {
            None
        };
        self.items.push(StyledChar {
            ch,
            style,
            explicit_x,
        });
        self.cursor_x += cw;
    }

    /// Flush the current line onto `canvas` and reset the buffer.
    /// Returns the number of vertical dots advanced.
    pub fn flush(
        &mut self,
        canvas: &mut ThermalCanvas,
        align: Alignment,
        area_left: usize,
        area_width: usize,
        line_spacing: usize,
    ) -> usize {
        if self.items.is_empty() {
            let advance = line_spacing.max(24);
            canvas.advance_y(advance);
            self.cursor_x = 0;
            self.has_explicit_pos = false;
            return advance;
        }

        let max_h = self
            .items
            .iter()
            .map(|i| i.style.cell_height())
            .max()
            .unwrap_or(24);
        let usable_w = area_width.min(canvas.width.saturating_sub(area_left));

        if self.has_explicit_pos {
            // Positioned line (e.g. receiptline column tables via ESC $ / ESC \)
            let y_base = canvas.cursor_y;
            let mut cur_x = 0usize;
            for item in self.items.drain(..) {
                let x = item.explicit_x.unwrap_or(cur_x);
                let ch_h = item.style.cell_height();
                let y_off = max_h.saturating_sub(ch_h);
                canvas.draw_char(area_left + x, y_base + y_off, item.ch, item.style);
                cur_x = x + item.style.cell_width();
            }
            let advance = max_h.max(line_spacing);
            canvas.advance_y(advance);
            self.cursor_x = 0;
            self.has_explicit_pos = false;
            return advance;
        }

        // Split into wrapped visual rows if content exceeds usable_w
        let mut rows: Vec<Vec<StyledChar>> = Vec::new();
        let mut current_row: Vec<StyledChar> = Vec::new();
        let mut row_w = 0usize;

        for item in self.items.drain(..) {
            let cw = item.style.cell_width();
            if !current_row.is_empty() && row_w + cw > usable_w {
                rows.push(current_row);
                current_row = Vec::new();
                row_w = 0;
            }
            row_w += cw;
            current_row.push(item);
        }
        if !current_row.is_empty() {
            rows.push(current_row);
        }

        let mut total_advance = 0usize;
        for row in rows {
            let rw: usize = row.iter().map(|i| i.style.cell_width()).sum();
            let rh: usize = row
                .iter()
                .map(|i| i.style.cell_height())
                .max()
                .unwrap_or(24);
            let start_x = match align {
                Alignment::Left => area_left,
                Alignment::Center => area_left + usable_w.saturating_sub(rw) / 2,
                Alignment::Right => area_left + usable_w.saturating_sub(rw),
            };
            let y_base = canvas.cursor_y;
            let mut x = start_x;
            for item in row {
                let ch_h = item.style.cell_height();
                let y_off = rh.saturating_sub(ch_h);
                canvas.draw_char(x, y_base + y_off, item.ch, item.style);
                x += item.style.cell_width();
            }
            let advance = rh.max(line_spacing);
            canvas.advance_y(advance);
            total_advance += advance;
        }

        self.cursor_x = 0;
        self.has_explicit_pos = false;
        total_advance
    }
}
