//! High-fidelity ESC/POS wire parser, command tracer, status scanner, and thermal renderer.

use crate::canvas::{Alignment, LineBuffer, TextStyle, ThermalCanvas};
use crate::font::CodePage;
use crate::protocol::RenderedJob;
use crate::state::{CommandEntry, JobKind, PrinterState, Protocol};
use qrcode::EcLevel;

struct BufferedGraphic {
    width_px: usize,
    height_px: usize,
    scale_x: usize,
    scale_y: usize,
    data: Vec<u8>,
}

struct QrState {
    model: u8,
    module_size: u8,
    ecc: EcLevel,
    data: Vec<u8>,
}

impl Default for QrState {
    fn default() -> Self {
        Self {
            model: 50,
            module_size: 4,
            ecc: EcLevel::M,
            data: Vec::new(),
        }
    }
}

struct EscPosVm {
    paper_width: usize,
    canvas: ThermalCanvas,
    line: LineBuffer,
    style: TextStyle,
    align: Alignment,
    codepage: CodePage,
    line_spacing: usize,
    area_left: usize,
    area_width: usize,
    buffered_graphic: Option<BufferedGraphic>,
    qr: QrState,
    commands: Vec<CommandEntry>,
    cut_count: usize,
    drawer_kicks: usize,
    status_probes: usize,
    has_printable_activity: bool,
    segment_start: usize,
    max_band_rows: u32,
    overflow_fault: Option<String>,
}

impl EscPosVm {
    fn new(paper_width: usize, segment_start: usize, max_band_rows: u32) -> Self {
        Self {
            paper_width,
            canvas: ThermalCanvas::new(paper_width),
            line: LineBuffer::new(),
            style: TextStyle::default(),
            align: Alignment::Left,
            codepage: CodePage::Cp437,
            line_spacing: 30,
            area_left: 0,
            area_width: paper_width,
            buffered_graphic: None,
            qr: QrState::default(),
            commands: Vec::new(),
            cut_count: 0,
            drawer_kicks: 0,
            status_probes: 0,
            has_printable_activity: false,
            segment_start,
            max_band_rows,
            overflow_fault: None,
        }
    }

    /// Reproduce the real-hardware firmware raster buffer overflow: when a single
    /// raster band exceeds `max_band_rows`, the firmware rejects the raster header
    /// and prints the raw image bytes as CP437/CP858 text garbage.
    fn spill_raster_overflow(
        &mut self,
        offset: usize,
        cmd: &str,
        width_px: usize,
        rows: usize,
        raw_raster: &[u8],
    ) {
        self.flush_line_if_nonempty();
        let msg = format!(
            "BAND_OVERFLOW ({cmd} {width_px}×{rows}px > max {}px)",
            self.max_band_rows
        );
        self.trace(
            offset,
            format!("{cmd} OVERFLOW"),
            format!(
                "Raster band {width_px}×{rows} exceeds max_band_rows={} — firmware rejected header and printed raw raster bytes as text",
                self.max_band_rows
            ),
        );
        if self.overflow_fault.is_none() {
            self.overflow_fault = Some(msg);
        }
        // Cap spilled garbage to 1,600 bytes (~35–60 lines) so the receipt clearly
        // demonstrates raw-byte garbage without exhausting memory on huge images.
        let spill = &raw_raster[..raw_raster.len().min(1600)];
        let max_cols = (self.area_width / self.style.cell_width().max(1)).max(1);
        let mut col = 0usize;
        for &b in spill {
            match b {
                0x0A => {
                    self.flush_line();
                    col = 0;
                }
                0x0D | 0x00 => {}
                0x01..=0x1F => {
                    if b == 0x09 {
                        self.line.push(' ', self.style);
                        col += 1;
                    }
                }
                _ => {
                    let ch = self.codepage.decode_byte(b);
                    self.line.push(ch, self.style);
                    col += 1;
                    if col >= max_cols {
                        self.flush_line();
                        col = 0;
                    }
                }
            }
        }
        self.flush_line_if_nonempty();
        self.has_printable_activity = true;
    }

    fn reset_printer_state(&mut self) {
        self.style = TextStyle::default();
        self.align = Alignment::Left;
        self.codepage = CodePage::Cp437;
        self.line_spacing = 30;
        self.area_left = 0;
        self.area_width = self.paper_width;
        self.buffered_graphic = None;
    }

    fn trace(&mut self, offset: usize, code: impl Into<String>, description: impl Into<String>) {
        if self.commands.len() < 2000 {
            self.commands.push(CommandEntry {
                offset,
                code: code.into(),
                description: description.into(),
            });
        }
    }

    fn flush_line(&mut self) {
        self.line.flush(
            &mut self.canvas,
            self.align,
            self.area_left,
            self.area_width,
            self.line_spacing,
        );
    }

    fn flush_line_if_nonempty(&mut self) {
        if !self.line.is_empty() {
            self.flush_line();
        }
    }

    fn aligned_x(&self, content_width: usize) -> usize {
        let usable_w = self
            .area_width
            .min(self.canvas.width.saturating_sub(self.area_left));
        match self.align {
            Alignment::Left => self.area_left,
            Alignment::Center => self.area_left + usable_w.saturating_sub(content_width) / 2,
            Alignment::Right => self.area_left + usable_w.saturating_sub(content_width),
        }
    }

    fn finalize(mut self, raw_slice: &[u8], protocol: Protocol) -> Option<RenderedJob> {
        self.flush_line_if_nonempty();

        if !self.has_printable_activity && self.drawer_kicks == 0 && self.status_probes == 0 {
            return None;
        }

        // Pure cash drawer kick (e.g. ESC @ + ESC p + GS r 1) with no ink
        if !self.canvas.has_ink() && self.drawer_kicks > 0 {
            return Some(RenderedJob {
                protocol: Protocol::CashDrawer,
                kind: JobKind::CashDrawer,
                summary: format!("Cash Drawer Kick ({}× ESC p)", self.drawer_kicks),
                raw: raw_slice.to_vec(),
                png: Vec::new(),
                width: 0,
                height: 0,
                ink_pixels: 0,
                cut_count: self.cut_count,
                drawer_kicks: self.drawer_kicks,
                fault: self.overflow_fault,
                commands: self.commands,
                bands: Vec::new(),
            });
        }

        // Pure status probe (e.g. DLE EOT 1 or GS r 1) with no ink and no drawer kick
        if !self.canvas.has_ink() && self.status_probes > 0 {
            return Some(RenderedJob {
                protocol,
                kind: JobKind::StatusProbe,
                summary: format!("Status Probe ({}×)", self.status_probes),
                raw: raw_slice.to_vec(),
                png: Vec::new(),
                width: 0,
                height: 0,
                ink_pixels: 0,
                cut_count: self.cut_count,
                drawer_kicks: self.drawer_kicks,
                fault: self.overflow_fault,
                commands: self.commands,
                bands: Vec::new(),
            });
        }

        let ink_pixels = self.canvas.ink_pixels();
        let (png, width, height) = self.canvas.to_png();
        let bands = self.canvas.bands;
        let summary = format!(
            "Receipt {}×{} ({}{})",
            width,
            height,
            protocol.label(),
            if self.drawer_kicks > 0 {
                " + Drawer"
            } else {
                ""
            }
        );

        Some(RenderedJob {
            protocol,
            kind: JobKind::Receipt,
            summary,
            raw: raw_slice.to_vec(),
            png,
            width,
            height,
            ink_pixels,
            cut_count: self.cut_count,
            drawer_kicks: self.drawer_kicks,
            fault: self.overflow_fault,
            commands: self.commands,
            bands,
        })
    }
}

/// Protocol-aware scan of an ESC/POS byte stream to extract real-time status replies
/// (`GS r n` and `DLE EOT n`) without false-matching inside binary raster payloads.
pub fn scan_status_replies(data: &[u8], state: &PrinterState) -> Vec<Vec<u8>> {
    let mut replies = Vec::new();
    let mut i = 0usize;
    let len = data.len();

    while i < len {
        match data[i] {
            0x10 => {
                // DLE EOT n
                if i + 2 < len && data[i + 1] == 0x04 {
                    let n = data[i + 2];
                    replies.push(vec![state.escpos_dle_eot_byte(n)]);
                    i += 3;
                } else if i + 1 < len {
                    i += 2;
                } else {
                    break;
                }
            }
            0x1B => {
                // ESC sequences
                if i + 1 >= len {
                    break;
                }
                let cmd = data[i + 1];
                match cmd {
                    b'@' | b'2' => i += 2,
                    b'a' | b'E' | b'-' | b'!' | b'M' | b't' | b'R' | b'd' | b'J' | b'3' | b' '
                    | b'{' | b'G' | b'V' | b'c' => {
                        i = (i + 3).min(len);
                    }
                    b'$' | b'\\' => i = (i + 4).min(len),
                    b'p' => i = (i + 5).min(len),
                    b'*' => {
                        if i + 4 < len {
                            let m = data[i + 2];
                            let cols = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                            let bpc = if m == 32 || m == 33 { 3 } else { 1 };
                            i = (i + 5 + cols * bpc).min(len);
                        } else {
                            break;
                        }
                    }
                    b'D' => {
                        // Horizontal tab stops terminated by 0x00
                        i += 2;
                        while i < len && data[i] != 0 {
                            i += 1;
                        }
                        if i < len {
                            i += 1;
                        }
                    }
                    _ => i += 2,
                }
            }
            0x1D => {
                // GS sequences
                if i + 1 >= len {
                    break;
                }
                let cmd = data[i + 1];
                match cmd {
                    b'r' => {
                        if i + 2 < len {
                            let n = data[i + 2];
                            replies.push(vec![state.escpos_gs_r_byte(n)]);
                            i += 3;
                        } else {
                            break;
                        }
                    }
                    b'!' | b'B' | b'a' | b'w' | b'h' | b'H' | b'f' => {
                        i = (i + 3).min(len);
                    }
                    b'L' | b'W' => i = (i + 4).min(len),
                    b'V' => {
                        if i + 2 < len {
                            let m = data[i + 2];
                            if matches!(m, 65 | 66 | 97 | 98 | 103 | 104) {
                                i = (i + 4).min(len);
                            } else {
                                i += 3;
                            }
                        } else {
                            break;
                        }
                    }
                    b'v' => {
                        // GS v 0 m xL xH yL yH <data>
                        if i + 7 < len && data[i + 2] == b'0' {
                            let xb = (data[i + 4] as usize) | ((data[i + 5] as usize) << 8);
                            let yr = (data[i + 6] as usize) | ((data[i + 7] as usize) << 8);
                            let payload = xb.saturating_mul(yr);
                            i = (i + 8).saturating_add(payload).min(len);
                        } else {
                            break;
                        }
                    }
                    b'8' => {
                        // GS 8 L p1 p2 p3 p4 <payload>
                        if i + 6 < len && data[i + 2] == b'L' {
                            let p = u32::from_le_bytes([
                                data[i + 3],
                                data[i + 4],
                                data[i + 5],
                                data[i + 6],
                            ]) as usize;
                            i = (i + 7).saturating_add(p).min(len);
                        } else {
                            break;
                        }
                    }
                    b'(' => {
                        // GS ( <fn> pL pH <payload>
                        if i + 4 < len {
                            let p = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                            i = (i + 5).saturating_add(p).min(len);
                        } else {
                            break;
                        }
                    }
                    b'k' => {
                        if i + 2 < len {
                            let m = data[i + 2];
                            if m >= 65 {
                                if i + 3 < len {
                                    let n = data[i + 3] as usize;
                                    i = (i + 4 + n).min(len);
                                } else {
                                    break;
                                }
                            } else {
                                i += 3;
                                while i < len && data[i] != 0 {
                                    i += 1;
                                }
                                if i < len {
                                    i += 1;
                                }
                            }
                        } else {
                            break;
                        }
                    }
                    _ => i += 2,
                }
            }
            0x1C => {
                // FS sequences
                if i + 1 >= len {
                    break;
                }
                match data[i + 1] {
                    b'.' | b'&' => i += 2,
                    b'C' | b'-' => i = (i + 3).min(len),
                    b'S' | b'p' => i = (i + 4).min(len),
                    b'(' => {
                        if i + 4 < len {
                            let p = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                            i = (i + 5).saturating_add(p).min(len);
                        } else {
                            break;
                        }
                    }
                    _ => i += 2,
                }
            }
            _ => i += 1,
        }
    }

    replies
}

/// Parse an ESC/POS byte stream into one or more `RenderedJob`s (splitting cleanly on `GS V` cuts
/// when multiple receipts are sent in a single stream).
pub fn parse_and_render(
    data: &[u8],
    paper_width: usize,
    protocol: Protocol,
) -> Vec<RenderedJob> {
    parse_and_render_with_limit(data, paper_width, protocol, 0)
}

/// Same as `parse_and_render`, with an optional `max_band_rows` firmware buffer-overflow cap.
pub fn parse_and_render_with_limit(
    data: &[u8],
    paper_width: usize,
    protocol: Protocol,
    max_band_rows: u32,
) -> Vec<RenderedJob> {
    let mut jobs = Vec::new();
    let mut vm = EscPosVm::new(paper_width, 0, max_band_rows);
    let mut i = 0usize;
    let len = data.len();

    while i < len {
        let b = data[i];
        match b {
            0x0A => {
                // LF
                vm.flush_line();
                i += 1;
            }
            0x0D => {
                // CR: swallow if CRLF, otherwise flush
                if i + 1 < len && data[i + 1] == 0x0A {
                    i += 1;
                } else {
                    vm.flush_line_if_nonempty();
                    i += 1;
                }
            }
            0x09 => {
                // HT: advance to next 8-char tab stop
                let step = vm.style.cell_width() * 8;
                vm.line.move_x(step as isize);
                i += 1;
            }
            0x10 => {
                // DLE EOT n
                if i + 2 < len && data[i + 1] == 0x04 {
                    let n = data[i + 2];
                    vm.status_probes += 1;
                    vm.trace(
                        i,
                        format!("DLE EOT {n}"),
                        format!("Real-time status transmit (n={n})"),
                    );
                    i += 3;
                } else {
                    i += 1;
                }
            }
            0x1B => {
                // ESC
                if i + 1 >= len {
                    break;
                }
                let cmd = data[i + 1];
                match cmd {
                    b'@' => {
                        vm.flush_line_if_nonempty();
                        vm.reset_printer_state();
                        vm.trace(i, "ESC @", "Initialize printer");
                        i += 2;
                    }
                    b'a' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.align = match n {
                            1 | b'1' => Alignment::Center,
                            2 | b'2' => Alignment::Right,
                            _ => Alignment::Left,
                        };
                        vm.trace(i, format!("ESC a {n}"), format!("Align {:?}", vm.align));
                        i += 3;
                    }
                    b'E' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.bold = (n & 1) != 0;
                        vm.trace(
                            i,
                            format!("ESC E {n}"),
                            format!("Bold {}", if vm.style.bold { "ON" } else { "OFF" }),
                        );
                        i += 3;
                    }
                    b'-' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.underline = match n {
                            1 | b'1' => 1,
                            2 | b'2' => 2,
                            _ => 0,
                        };
                        vm.trace(
                            i,
                            format!("ESC - {n}"),
                            format!("Underline mode {}", vm.style.underline),
                        );
                        i += 3;
                    }
                    b'!' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.font_b = (n & 0x01) != 0;
                        vm.style.bold = (n & 0x08) != 0;
                        vm.style.scale_h = if (n & 0x10) != 0 { 2 } else { 1 };
                        vm.style.scale_w = if (n & 0x20) != 0 { 2 } else { 1 };
                        vm.style.underline = if (n & 0x80) != 0 { 1 } else { 0 };
                        vm.trace(
                            i,
                            format!("ESC ! 0x{n:02X}"),
                            format!(
                                "Print mode (Font {}, {}×{}, bold={})",
                                if vm.style.font_b { "B" } else { "A" },
                                vm.style.scale_w,
                                vm.style.scale_h,
                                vm.style.bold
                            ),
                        );
                        i += 3;
                    }
                    b'M' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.font_b = (n & 1) != 0;
                        vm.trace(
                            i,
                            format!("ESC M {n}"),
                            format!("Select Font {}", if vm.style.font_b { "B" } else { "A" }),
                        );
                        i += 3;
                    }
                    b't' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.codepage = CodePage::from_escpos(n);
                        vm.trace(
                            i,
                            format!("ESC t {n}"),
                            format!("Select codepage {:?}", vm.codepage),
                        );
                        i += 3;
                    }
                    b'R' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.trace(i, format!("ESC R {n}"), "Select international charset");
                        i += 3;
                    }
                    b'd' if i + 2 < len => {
                        let n = data[i + 2] as usize;
                        vm.flush_line_if_nonempty();
                        vm.canvas.advance_y(n * vm.line_spacing.max(24));
                        vm.trace(i, format!("ESC d {n}"), format!("Feed {n} line(s)"));
                        i += 3;
                    }
                    b'J' if i + 2 < len => {
                        let n = data[i + 2] as usize;
                        vm.flush_line_if_nonempty();
                        vm.canvas.advance_y(n);
                        vm.trace(i, format!("ESC J {n}"), format!("Feed {n} dots"));
                        i += 3;
                    }
                    b'2' => {
                        vm.line_spacing = 30;
                        vm.trace(i, "ESC 2", "Default line spacing (30 dots)");
                        i += 2;
                    }
                    b'3' if i + 2 < len => {
                        let n = data[i + 2] as usize;
                        vm.line_spacing = n;
                        vm.trace(i, format!("ESC 3 {n}"), format!("Set line spacing {n} dots"));
                        i += 3;
                    }
                    b'$' if i + 3 < len => {
                        let pos = (data[i + 2] as usize) | ((data[i + 3] as usize) << 8);
                        vm.line.set_x(pos);
                        vm.trace(
                            i,
                            format!("ESC $ {pos}"),
                            format!("Set absolute X position = {pos} dots"),
                        );
                        i += 4;
                    }
                    b'\\' if i + 3 < len => {
                        let delta = i16::from_le_bytes([data[i + 2], data[i + 3]]) as isize;
                        vm.line.move_x(delta);
                        vm.trace(
                            i,
                            format!("ESC \\ {delta}"),
                            format!("Relative X position += {delta} dots"),
                        );
                        i += 4;
                    }
                    b'p' if i + 4 < len => {
                        let m = data[i + 2];
                        let t1 = data[i + 3];
                        let t2 = data[i + 4];
                        vm.drawer_kicks += 1;
                        let pin = if (m & 1) == 0 { "Pin 2" } else { "Pin 5" };
                        vm.trace(
                            i,
                            format!("ESC p {m} {t1} {t2}"),
                            format!("Cash drawer kick ({pin}, on={}ms, off={}ms)", t1 as u32 * 2, t2 as u32 * 2),
                        );
                        i += 5;
                    }
                    b'*' if i + 4 < len => {
                        // ESC * m nL nH <data>
                        let m = data[i + 2];
                        let cols = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                        let (dots_tall, scale_x, scale_y) = match m {
                            0 => (8, 2, 3),
                            1 => (8, 1, 3),
                            32 => (24, 2, 1),
                            33 => (24, 1, 1),
                            _ => (8, 1, 1),
                        };
                        let bytes_needed = cols * (dots_tall / 8);
                        let start = i + 5;
                        let end = (start + bytes_needed).min(len);
                        vm.flush_line_if_nonempty();
                        let dst_x = vm.aligned_x(cols * scale_x);
                        let dst_y = vm.canvas.cursor_y;
                        vm.canvas.blit_column_image(
                            dst_x,
                            dst_y,
                            cols,
                            dots_tall,
                            &data[start..end],
                            scale_x,
                            scale_y,
                        );
                        vm.canvas.record_band(
                            dst_y,
                            cols * scale_x,
                            dots_tall * scale_y,
                            end - start,
                            format!("ESC * m={m}"),
                        );
                        vm.canvas.advance_y(dots_tall * scale_y);
                        vm.has_printable_activity = true;
                        vm.trace(
                            i,
                            format!("ESC * {m} ({cols}×{dots_tall})"),
                            format!("Bit image column mode m={m}, {cols} cols × {dots_tall} dots"),
                        );
                        i = end;
                    }
                    b' ' | b'{' | b'G' | b'V' if i + 2 < len => {
                        i += 3;
                    }
                    b'D' => {
                        i += 2;
                        while i < len && data[i] != 0 {
                            i += 1;
                        }
                        if i < len {
                            i += 1;
                        }
                    }
                    _ => {
                        i += 2;
                    }
                }
            }
            0x1D => {
                // GS
                if i + 1 >= len {
                    break;
                }
                let cmd = data[i + 1];
                match cmd {
                    b'!' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.scale_w = ((n >> 4) & 0x07) + 1;
                        vm.style.scale_h = (n & 0x07) + 1;
                        vm.trace(
                            i,
                            format!("GS ! 0x{n:02X}"),
                            format!("Character scale {}×{}", vm.style.scale_w, vm.style.scale_h),
                        );
                        i += 3;
                    }
                    b'B' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.style.reverse = (n & 1) != 0;
                        vm.trace(
                            i,
                            format!("GS B {n}"),
                            format!("Reverse video {}", if vm.style.reverse { "ON" } else { "OFF" }),
                        );
                        i += 3;
                    }
                    b'L' if i + 3 < len => {
                        let m = (data[i + 2] as usize) | ((data[i + 3] as usize) << 8);
                        vm.area_left = m.min(vm.paper_width.saturating_sub(16));
                        vm.trace(i, format!("GS L {m}"), format!("Left margin = {m} dots"));
                        i += 4;
                    }
                    b'W' if i + 3 < len => {
                        let w = (data[i + 2] as usize) | ((data[i + 3] as usize) << 8);
                        vm.area_width = if w == 0 {
                            vm.paper_width
                        } else {
                            w.min(vm.paper_width)
                        };
                        vm.trace(i, format!("GS W {w}"), format!("Print area width = {w} dots"));
                        i += 4;
                    }
                    b'V' if i + 2 < len => {
                        let m = data[i + 2];
                        let (cmd_len, cut_desc) = match m {
                            0 | 48 => (3, "Full cut"),
                            1 | 49 => (3, "Partial cut"),
                            65 | 97 | 103 if i + 3 < len => (4, "Feed & full cut"),
                            66 | 98 | 104 if i + 3 < len => (4, "Feed & partial cut"),
                            _ => (3, "Cut"),
                        };
                        vm.flush_line_if_nonempty();
                        vm.cut_count += 1;
                        vm.trace(i, format!("GS V {m}"), cut_desc);
                        i += cmd_len;

                        // Consume an immediately following `GS r n` status check as part of this receipt
                        if i + 2 < len && data[i] == 0x1D && data[i + 1] == b'r' {
                            let n = data[i + 2];
                            vm.status_probes += 1;
                            vm.trace(i, format!("GS r {n}"), format!("Transmit status (n={n})"));
                            i += 3;
                        }

                        // If meaningful data remains after this cut, split into separate receipt jobs!
                        if has_remaining_content(&data[i..]) && vm.canvas.has_ink() {
                            let seg_start = vm.segment_start;
                            if let Some(job) = vm.finalize(&data[seg_start..i], protocol) {
                                jobs.push(job);
                            }
                            vm = EscPosVm::new(paper_width, i, max_band_rows);
                        }
                    }
                    b'v' if i + 7 < len && data[i + 2] == b'0' => {
                        // GS v 0 m xL xH yL yH <data>
                        let m = data[i + 3];
                        let x_bytes = (data[i + 4] as usize) | ((data[i + 5] as usize) << 8);
                        let y_rows = (data[i + 6] as usize) | ((data[i + 7] as usize) << 8);
                        let (sx, sy) = match m {
                            1 | b'1' => (2, 1),
                            2 | b'2' => (1, 2),
                            3 | b'3' => (2, 2),
                            _ => (1, 1),
                        };
                        let payload_len = x_bytes.saturating_mul(y_rows);
                        let start = i + 8;
                        let end = start.saturating_add(payload_len).min(len);
                        let width_px = x_bytes * 8;

                        if vm.max_band_rows > 0 && y_rows > vm.max_band_rows as usize {
                            vm.spill_raster_overflow(i, "GS v 0", width_px, y_rows, &data[start..end]);
                        } else {
                            vm.flush_line_if_nonempty();
                            let dst_x = vm.aligned_x(width_px * sx);
                            let dst_y = vm.canvas.cursor_y;
                            vm.canvas.blit_raster(
                                dst_x,
                                dst_y,
                                width_px,
                                y_rows,
                                x_bytes,
                                &data[start..end],
                                sx,
                                sy,
                            );
                            vm.canvas.record_band(
                                dst_y,
                                width_px * sx,
                                y_rows * sy,
                                end - start,
                                "GS v 0",
                            );
                            vm.canvas.advance_y(y_rows * sy);
                            vm.has_printable_activity = true;
                            vm.trace(
                                i,
                                format!("GS v 0 m={m}"),
                                format!(
                                    "Raster bit image {}×{} ({} bytes, scale {}×{})",
                                    width_px, y_rows, payload_len, sx, sy
                                ),
                            );
                        }
                        i = end;
                    }
                    b'8' if i + 6 < len && data[i + 2] == b'L' => {
                        // GS 8 L p1 p2 p3 p4 m fn ...
                        let p = u32::from_le_bytes([
                            data[i + 3],
                            data[i + 4],
                            data[i + 5],
                            data[i + 6],
                        ]) as usize;
                        let start = i + 7;
                        let end = start.saturating_add(p).min(len);
                        handle_gs_l(&mut vm, i, "GS 8 L", &data[start..end]);
                        i = end;
                    }
                    b'(' if i + 4 < len => {
                        let sub = data[i + 2];
                        let p = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                        let start = i + 5;
                        let end = start.saturating_add(p).min(len);
                        let payload = &data[start..end];
                        match sub {
                            b'L' => handle_gs_l(&mut vm, i, "GS ( L", payload),
                            b'k' => handle_gs_k(&mut vm, i, payload),
                            _ => {
                                vm.trace(
                                    i,
                                    format!("GS ( {}", sub as char),
                                    format!("Extended function ({p} bytes)"),
                                );
                            }
                        }
                        i = end;
                    }
                    b'r' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.status_probes += 1;
                        vm.trace(i, format!("GS r {n}"), format!("Transmit status (n={n})"));
                        i += 3;
                    }
                    b'a' if i + 2 < len => {
                        let n = data[i + 2];
                        vm.trace(i, format!("GS a {n}"), "Enable/disable ASB");
                        i += 3;
                    }
                    b'k' if i + 2 < len => {
                        let m = data[i + 2];
                        let (bc_data, next_i) = if m >= 65 && i + 3 < len {
                            let n = data[i + 3] as usize;
                            let end = (i + 4 + n).min(len);
                            (&data[i + 4..end], end)
                        } else {
                            let start = i + 3;
                            let mut end = start;
                            while end < len && data[end] != 0 {
                                end += 1;
                            }
                            (&data[start..end], (end + 1).min(len))
                        };
                        let text = String::from_utf8_lossy(bc_data).to_string();
                        vm.flush_line_if_nonempty();
                        draw_simple_barcode(&mut vm, &text);
                        vm.has_printable_activity = true;
                        vm.trace(
                            i,
                            format!("GS k {m}"),
                            format!("1D Barcode ({text})"),
                        );
                        i = next_i;
                    }
                    b'w' | b'h' | b'H' | b'f' if i + 2 < len => {
                        i += 3;
                    }
                    _ => {
                        i += 2;
                    }
                }
            }
            0x1C => {
                // FS commands (used by receiptline for Kanji init/reset/underline)
                if i + 1 >= len {
                    break;
                }
                match data[i + 1] {
                    b'.' | b'&' => i += 2,
                    b'C' | b'-' => i = (i + 3).min(len),
                    b'S' | b'p' => i = (i + 4).min(len),
                    b'(' if i + 4 < len => {
                        let p = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                        i = (i + 5).saturating_add(p).min(len);
                    }
                    _ => i += 2,
                }
            }
            0x00..=0x1F => {
                // Other non-printable control bytes
                i += 1;
            }
            _ => {
                // Printable text byte (decoded with current codepage)
                let ch = vm.codepage.decode_byte(b);
                vm.line.push(ch, vm.style);
                vm.has_printable_activity = true;
                i += 1;
            }
        }
    }

    let seg_start = vm.segment_start;
    if let Some(job) = vm.finalize(&data[seg_start..], protocol) {
        jobs.push(job);
    }

    jobs
}

fn handle_gs_l(vm: &mut EscPosVm, offset: usize, prefix: &str, payload: &[u8]) {
    if payload.len() < 2 {
        return;
    }
    let _m = payload[0];
    let fn_code = payload[1];
    match fn_code {
        112 => {
            // Store raster graphic in print buffer:
            // [m, fn=112, a, bx, by, c, xL, xH, yL, yH, d1..dk]
            if payload.len() >= 10 {
                let bx = (payload[3] as usize).clamp(1, 2);
                let by = (payload[4] as usize).clamp(1, 2);
                let w = (payload[6] as usize) | ((payload[7] as usize) << 8);
                let h = (payload[8] as usize) | ((payload[9] as usize) << 8);
                let img_data = payload[10..].to_vec();
                vm.buffered_graphic = Some(BufferedGraphic {
                    width_px: w,
                    height_px: h,
                    scale_x: bx,
                    scale_y: by,
                    data: img_data,
                });
                vm.trace(
                    offset,
                    format!("{prefix} fn=112"),
                    format!("Store raster graphic {w}×{h} (scale {bx}×{by})"),
                );
            }
        }
        50 => {
            // Print buffered graphic
            if let Some(g) = vm.buffered_graphic.take() {
                if vm.max_band_rows > 0 && g.height_px > vm.max_band_rows as usize {
                    vm.spill_raster_overflow(
                        offset,
                        &format!("{prefix} fn=112"),
                        g.width_px,
                        g.height_px,
                        &g.data,
                    );
                } else {
                    vm.flush_line_if_nonempty();
                    let bytes_per_row = g.width_px.div_ceil(8);
                    let dst_x = vm.aligned_x(g.width_px * g.scale_x);
                    let dst_y = vm.canvas.cursor_y;
                    vm.canvas.blit_raster(
                        dst_x,
                        dst_y,
                        g.width_px,
                        g.height_px,
                        bytes_per_row,
                        &g.data,
                        g.scale_x,
                        g.scale_y,
                    );
                    vm.canvas.record_band(
                        dst_y,
                        g.width_px * g.scale_x,
                        g.height_px * g.scale_y,
                        g.data.len(),
                        format!("{prefix} fn=112"),
                    );
                    vm.canvas.advance_y(g.height_px * g.scale_y);
                    vm.has_printable_activity = true;
                    vm.trace(
                        offset,
                        format!("{prefix} fn=50"),
                        format!("Print buffered graphic ({}×{})", g.width_px, g.height_px),
                    );
                }
            } else {
                vm.trace(offset, format!("{prefix} fn=50"), "Print buffered graphic (empty)");
            }
        }
        _ => {
            vm.trace(
                offset,
                format!("{prefix} fn={fn_code}"),
                format!("Graphics command fn={fn_code} ({} bytes)", payload.len()),
            );
        }
    }
}

fn handle_gs_k(vm: &mut EscPosVm, offset: usize, payload: &[u8]) {
    if payload.len() < 2 {
        return;
    }
    let cn = payload[0];
    let fn_code = payload[1];
    if cn != 49 {
        vm.trace(
            offset,
            format!("GS ( k cn={cn} fn={fn_code}"),
            "2D symbol command",
        );
        return;
    }
    match fn_code {
        65 if payload.len() >= 3 => {
            vm.qr.model = payload[2];
            vm.trace(
                offset,
                format!("GS ( k fn=65 model={}", vm.qr.model),
                "QR: select model",
            );
        }
        67 if payload.len() >= 3 => {
            vm.qr.module_size = payload[2].clamp(1, 16);
            vm.trace(
                offset,
                format!("GS ( k fn=67 size={}", vm.qr.module_size),
                format!("QR: module size = {} dots", vm.qr.module_size),
            );
        }
        69 if payload.len() >= 3 => {
            vm.qr.ecc = match payload[2] {
                48 => EcLevel::L,
                49 => EcLevel::M,
                50 => EcLevel::Q,
                51 => EcLevel::H,
                _ => EcLevel::M,
            };
            vm.trace(
                offset,
                format!("GS ( k fn=69 ecc={:?}", vm.qr.ecc),
                "QR: select error correction",
            );
        }
        80 if payload.len() >= 3 => {
            vm.qr.data = payload[3..].to_vec();
            let preview = String::from_utf8_lossy(&vm.qr.data);
            vm.trace(
                offset,
                "GS ( k fn=80",
                format!("QR: store data ({} bytes: {:?})", vm.qr.data.len(), preview),
            );
        }
        81 => {
            vm.flush_line_if_nonempty();
            if !vm.qr.data.is_empty() {
                match vm.canvas.draw_qr(
                    &vm.qr.data,
                    vm.qr.module_size,
                    vm.qr.ecc,
                    vm.align,
                    vm.area_left,
                    vm.area_width,
                ) {
                    Ok((w, h)) => {
                        vm.has_printable_activity = true;
                        vm.trace(offset, "GS ( k fn=81", format!("QR: print ({w}×{h} dots)"));
                    }
                    Err(e) => {
                        vm.trace(offset, "GS ( k fn=81", format!("QR: render failed ({e})"));
                    }
                }
            }
        }
        _ => {
            vm.trace(offset, format!("GS ( k fn={fn_code}"), "QR command");
        }
    }
}

fn draw_simple_barcode(vm: &mut EscPosVm, text: &str) {
    // Draw clean visual bars + HRI text underneath
    let bar_h = 56usize;
    let bar_w = (text.len().max(4) * 14).min(vm.area_width.saturating_sub(16));
    let dst_x = vm.aligned_x(bar_w);
    let dst_y = vm.canvas.cursor_y;
    vm.canvas.ensure_height(dst_y + bar_h + 26);

    let mut x = dst_x;
    for (idx, b) in text.bytes().enumerate() {
        let pattern = ((b as u16) * 37 + (idx as u16) * 13) | 0x05;
        for bit in 0..7 {
            if x >= dst_x + bar_w {
                break;
            }
            if (pattern & (1 << bit)) != 0 {
                for y in dst_y..dst_y + bar_h {
                    vm.canvas.set_pixel(x, y, true);
                    vm.canvas.set_pixel(x + 1, y, true);
                }
            }
            x += 2;
        }
    }
    vm.canvas.advance_y(bar_h + 4);
    for ch in text.chars() {
        vm.line.push(
            ch,
            TextStyle {
                font_b: true,
                ..TextStyle::default()
            },
        );
    }
    vm.flush_line();
}

fn has_remaining_content(rest: &[u8]) -> bool {
    rest.iter().any(|&b| b >= 0x20 || b == 0x1B || b == 0x1D)
}
