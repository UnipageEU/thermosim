//! StarPRNT / Star Graphic Raster / Star Line wire parser, ASB status scanner, and renderer.

use crate::canvas::{Alignment, LineBuffer, TextStyle, ThermalCanvas};
use crate::font::CodePage;
use crate::protocol::RenderedJob;
use crate::state::{CommandEntry, JobKind, PrinterState, Protocol};
use qrcode::EcLevel;

/// Protocol-aware scan for Star ASB status requests (`ESC ACK SOH`, `ESC GS ETX`, `ENQ`),
/// accurately skipping binary raster rows (`b nL nH <data>` and `ESC GS S ...`).
pub fn scan_status_replies(data: &[u8], state: &PrinterState) -> Vec<Vec<u8>> {
    let mut replies = Vec::new();
    let mut i = 0usize;
    let len = data.len();
    let mut raster_mode = false;

    while i < len {
        if raster_mode {
            match data[i] {
                b'b' | b'k' if i + 2 < len => {
                    let count = (data[i + 1] as usize) | ((data[i + 2] as usize) << 8);
                    i = (i + 3).saturating_add(count).min(len);
                }
                0x1B => {
                    if i + 3 < len && data[i + 1] == b'*' && data[i + 2] == b'r' {
                        let sub = data[i + 3];
                        i += 4;
                        if sub == b'B' {
                            raster_mode = false;
                        } else if matches!(sub, b'P' | b'E' | b'Y' | b'F' | b'T' | b'Q' | b'm' | b'D' | b'C') {
                            while i < len && data[i] != 0 {
                                i += 1;
                            }
                            if i < len {
                                i += 1;
                            }
                        }
                    } else if i + 2 < len && data[i + 1] == 0x0C && data[i + 2] == 0x00 {
                        i += 3;
                    } else if i + 2 < len && data[i + 1] == 0x06 && data[i + 2] == 0x01 {
                        replies.push(state.star_asb_frame().to_vec());
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
            continue;
        }

        match data[i] {
            0x05 => {
                // ENQ
                replies.push(state.star_asb_frame().to_vec());
                i += 1;
            }
            0x1B => {
                if i + 1 >= len {
                    break;
                }
                match data[i + 1] {
                    0x06 => {
                        // ESC ACK SOH
                        if i + 2 < len && data[i + 2] == 0x01 {
                            replies.push(state.star_asb_frame().to_vec());
                            i += 3;
                        } else {
                            i += 2;
                        }
                    }
                    b'*' if i + 3 < len && data[i + 2] == b'r' => {
                        let sub = data[i + 3];
                        i += 4;
                        if sub == b'A' {
                            raster_mode = true;
                        }
                    }
                    0x1D => {
                        // ESC GS ...
                        if i + 2 >= len {
                            break;
                        }
                        match data[i + 2] {
                            0x03 => {
                                // ESC GS ETX s n1 n2 (6 bytes total)
                                replies.push(state.star_asb_frame().to_vec());
                                i = (i + 6).min(len);
                            }
                            b'S' if i + 8 < len => {
                                // ESC GS S m xL xH yL yH n <data>
                                let xb = (data[i + 4] as usize) | ((data[i + 5] as usize) << 8);
                                let yr = (data[i + 6] as usize) | ((data[i + 7] as usize) << 8);
                                let payload = xb.saturating_mul(yr);
                                i = (i + 9).saturating_add(payload).min(len);
                            }
                            b'y' if i + 4 < len => {
                                match data[i + 3] {
                                    b'S' => i = (i + 6).min(len),
                                    b'D' if i + 7 < len => {
                                        let n = (data[i + 6] as usize)
                                            | ((data[i + 7] as usize) << 8);
                                        i = (i + 8).saturating_add(n).min(len);
                                    }
                                    b'P' => i += 4,
                                    _ => i += 4,
                                }
                            }
                            b'A' | b'R' => i = (i + 5).min(len),
                            b'a' | b't' => i = (i + 4).min(len),
                            _ => i += 3,
                        }
                    }
                    0x1E => {
                        // ESC RS <subcmd> <n>
                        i = (i + 4).min(len);
                    }
                    b'i' | b's' => i = (i + 4).min(len),
                    b'd' | b'-' | b'l' | b'Q' | b'z' | b' ' | b'R' | b'$' => {
                        i = (i + 3).min(len);
                    }
                    b'b' => {
                        // ESC b ... RS (0x1E)
                        i += 2;
                        while i < len && data[i] != 0x1E {
                            i += 1;
                        }
                        if i < len {
                            i += 1;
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

/// Parse and render a Star Graphic Raster, Star Line, Star BEL cash drawer, or Star status stream.
pub fn parse_and_render(data: &[u8], paper_width: usize) -> Vec<RenderedJob> {
    if data.is_empty() {
        return Vec::new();
    }

    // Standalone BEL cash drawer kick(s)
    if data.iter().all(|&b| b == 0x07) {
        let kicks = data.len();
        return vec![RenderedJob {
            protocol: Protocol::CashDrawer,
            kind: JobKind::CashDrawer,
            summary: format!("Cash Drawer Kick ({kicks}× Star BEL)"),
            raw: data.to_vec(),
            png: Vec::new(),
            width: 0,
            height: 0,
            ink_pixels: 0,
            cut_count: 0,
            drawer_kicks: kicks,
            fault: None,
            commands: vec![CommandEntry {
                offset: 0,
                code: "BEL (0x07)".into(),
                description: format!("Star cash drawer pulse ({kicks}×)"),
            }],
            bands: Vec::new(),
        }];
    }

    let mut canvas = ThermalCanvas::new(paper_width);
    let mut line = LineBuffer::new();
    let mut style = TextStyle::default();
    let mut align = Alignment::Left;
    let mut codepage = CodePage::Cp437;
    let mut line_spacing = 30usize;
    let mut area_left = 0usize;
    let mut area_width = paper_width;
    let mut raster_mode = false;
    let mut is_star_graphic = false;
    let mut raster_rows_count = 0usize;
    let mut cut_count = 0usize;
    let mut drawer_kicks = 0usize;
    let mut status_probes = 0usize;
    let mut commands: Vec<CommandEntry> = Vec::new();

    // Star Line QR state
    let mut qr_module: u8 = 4;
    let mut qr_ecc = EcLevel::M;
    let mut qr_data: Vec<u8> = Vec::new();

    let mut trace = |offset: usize, code: String, description: String| {
        if commands.len() < 2000 {
            commands.push(CommandEntry {
                offset,
                code,
                description,
            });
        }
    };

    let mut i = 0usize;
    let len = data.len();

    while i < len {
        if raster_mode {
            match data[i] {
                b'b' | b'k' if i + 2 < len => {
                    let count = (data[i + 1] as usize) | ((data[i + 2] as usize) << 8);
                    let start = i + 3;
                    let end = start.saturating_add(count).min(len);
                    let row_data = &data[start..end];
                    let y = canvas.cursor_y;
                    canvas.blit_raster(0, y, count * 8, 1, count, row_data, 1, 1);
                    canvas.record_scanline_band(y, count * 8, row_data.len(), "Star 'b'");
                    canvas.advance_y(1);
                    raster_rows_count += 1;
                    i = end;
                }
                0x1B => {
                    if i + 3 < len && data[i + 1] == b'*' && data[i + 2] == b'r' {
                        let sub = data[i + 3];
                        let cmd_offset = i;
                        i += 4;
                        match sub {
                            b'B' => {
                                if raster_rows_count > 0 {
                                    trace(
                                        cmd_offset,
                                        "b <rows>".into(),
                                        format!("Star Graphic raster: {raster_rows_count} row(s)"),
                                    );
                                    raster_rows_count = 0;
                                }
                                raster_mode = false;
                                trace(cmd_offset, "ESC * r B".into(), "Exit Star raster mode".into());
                            }
                            b'R' => {
                                trace(cmd_offset, "ESC * r R".into(), "Reset Star raster mode".into());
                            }
                            b'P' | b'E' | b'Y' | b'F' | b'T' | b'Q' | b'm' | b'D' | b'C' => {
                                let param_start = i;
                                while i < len && data[i] != 0 {
                                    i += 1;
                                }
                                let param =
                                    String::from_utf8_lossy(&data[param_start..i]).to_string();
                                if i < len {
                                    i += 1; // consume NUL
                                }
                                if sub == b'Y' {
                                    if let Ok(dots) = param.parse::<usize>() {
                                        canvas.advance_y(dots);
                                        trace(
                                            cmd_offset,
                                            format!("ESC * r Y {dots}"),
                                            format!("Star raster vertical feed {dots} dots"),
                                        );
                                    }
                                } else if sub == b'P' {
                                    trace(
                                        cmd_offset,
                                        format!("ESC * r P {param}"),
                                        "Star raster print mode".into(),
                                    );
                                } else if sub == b'E' {
                                    trace(
                                        cmd_offset,
                                        format!("ESC * r E {param}"),
                                        "Star raster EOT cut mode".into(),
                                    );
                                }
                            }
                            _ => {}
                        }
                    } else if i + 2 < len && data[i + 1] == 0x0C && data[i + 2] == 0x00 {
                        if raster_rows_count > 0 {
                            trace(
                                i,
                                "b <rows>".into(),
                                format!("Star Graphic raster: {raster_rows_count} row(s)"),
                            );
                            raster_rows_count = 0;
                        }
                        cut_count += 1;
                        trace(i, "ESC FF NUL".into(), "Star raster form feed / cut".into());
                        i += 3;
                    } else if i + 2 < len && data[i + 1] == 0x06 && data[i + 2] == 0x01 {
                        status_probes += 1;
                        trace(i, "ESC ACK SOH".into(), "Star ASB status request".into());
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                0x07 => {
                    drawer_kicks += 1;
                    trace(i, "BEL".into(), "Star cash drawer kick".into());
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }

        // Non-raster (Star Line / StarPRNT) mode
        match data[i] {
            0x07 => {
                drawer_kicks += 1;
                trace(i, "BEL (0x07)".into(), "Star cash drawer kick".into());
                i += 1;
            }
            0x05 => {
                status_probes += 1;
                trace(i, "ENQ (0x05)".into(), "Star ASB status enquiry".into());
                i += 1;
            }
            0x0A => {
                line.flush(&mut canvas, align, area_left, area_width, line_spacing);
                i += 1;
            }
            0x0D => {
                if i + 1 < len && data[i + 1] == 0x0A {
                    i += 1;
                } else if !line.is_empty() {
                    line.flush(&mut canvas, align, area_left, area_width, line_spacing);
                    i += 1;
                } else {
                    i += 1;
                }
            }
            0x0F | 0x12 => {
                // SI / DC2 (upside-down on/off)
                i += 1;
            }
            0x1B => {
                if i + 1 >= len {
                    break;
                }
                match data[i + 1] {
                    b'@' => {
                        if !line.is_empty() {
                            line.flush(&mut canvas, align, area_left, area_width, line_spacing);
                        }
                        style = TextStyle::default();
                        align = Alignment::Left;
                        codepage = CodePage::Cp437;
                        line_spacing = 30;
                        area_left = 0;
                        area_width = paper_width;
                        trace(i, "ESC @".into(), "Initialize Star printer".into());
                        i += 2;
                    }
                    0x06 if i + 2 < len && data[i + 2] == 0x01 => {
                        status_probes += 1;
                        trace(i, "ESC ACK SOH".into(), "Star ASB status request".into());
                        i += 3;
                    }
                    b'*' if i + 3 < len && data[i + 2] == b'r' => {
                        let sub = data[i + 3];
                        if sub == b'A' {
                            raster_mode = true;
                            is_star_graphic = true;
                            trace(i, "ESC * r A".into(), "Enter Star Graphic raster mode".into());
                        }
                        i += 4;
                    }
                    0x1E if i + 3 < len => {
                        let sub = data[i + 2];
                        let n = data[i + 3];
                        trace(
                            i,
                            format!("ESC RS {} {}", sub as char, n),
                            match sub {
                                b'a' => format!("Star ASB setting (n={n})"),
                                b'F' => format!("Star font select (n={n})"),
                                b'R' => format!("Star international charset (n={n})"),
                                _ => format!("Star RS command (n={n})"),
                            },
                        );
                        i += 4;
                    }
                    0x1D if i + 2 < len => {
                        // ESC GS ...
                        match data[i + 2] {
                            b'a' if i + 3 < len => {
                                let n = data[i + 3];
                                align = match n {
                                    1 | b'1' => Alignment::Center,
                                    2 | b'2' => Alignment::Right,
                                    _ => Alignment::Left,
                                };
                                trace(i, format!("ESC GS a {n}"), format!("Star align {align:?}"));
                                i += 4;
                            }
                            b'A' if i + 4 < len => {
                                let pos = (data[i + 3] as usize) | ((data[i + 4] as usize) << 8);
                                line.set_x(pos);
                                trace(i, format!("ESC GS A {pos}"), format!("Absolute X = {pos}"));
                                i += 5;
                            }
                            b'R' if i + 4 < len => {
                                let delta =
                                    i16::from_le_bytes([data[i + 3], data[i + 4]]) as isize;
                                line.move_x(delta);
                                trace(i, format!("ESC GS R {delta}"), format!("Relative X += {delta}"));
                                i += 5;
                            }
                            b't' if i + 3 < len => {
                                let n = data[i + 3];
                                codepage = CodePage::from_star(n);
                                trace(
                                    i,
                                    format!("ESC GS t {n}"),
                                    format!("Star codepage {codepage:?}"),
                                );
                                i += 4;
                            }
                            0x03 => {
                                status_probes += 1;
                                trace(
                                    i,
                                    "ESC GS ETX".into(),
                                    "Star end-of-job ASB status request".into(),
                                );
                                i = (i + 6).min(len);
                            }
                            b'S' if i + 8 < len => {
                                // ESC GS S m xL xH yL yH n <data>
                                let xb = (data[i + 4] as usize) | ((data[i + 5] as usize) << 8);
                                let yr = (data[i + 6] as usize) | ((data[i + 7] as usize) << 8);
                                let payload_len = xb.saturating_mul(yr);
                                let start = i + 9;
                                let end = start.saturating_add(payload_len).min(len);
                                if !line.is_empty() {
                                    line.flush(
                                        &mut canvas,
                                        align,
                                        area_left,
                                        area_width,
                                        line_spacing,
                                    );
                                }
                                let width_px = xb * 8;
                                let usable_w =
                                    area_width.min(canvas.width.saturating_sub(area_left));
                                let dst_x = match align {
                                    Alignment::Left => area_left,
                                    Alignment::Center => {
                                        area_left + usable_w.saturating_sub(width_px) / 2
                                    }
                                    Alignment::Right => {
                                        area_left + usable_w.saturating_sub(width_px)
                                    }
                                };
                                let dst_y = canvas.cursor_y;
                                canvas.blit_raster(
                                    dst_x,
                                    dst_y,
                                    width_px,
                                    yr,
                                    xb,
                                    &data[start..end],
                                    1,
                                    1,
                                );
                                canvas.record_band(dst_y, width_px, yr, end - start, "ESC GS S");
                                canvas.advance_y(yr);
                                trace(
                                    i,
                                    "ESC GS S".into(),
                                    format!("Star raster image {}×{}", width_px, yr),
                                );
                                i = end;
                            }
                            b'y' if i + 3 < len => {
                                // Star QR: ESC GS y S/D/P
                                match data[i + 3] {
                                    b'S' if i + 5 < len => {
                                        let param = data[i + 4];
                                        let val = data[i + 5];
                                        match param {
                                            1 => {
                                                qr_ecc = match val {
                                                    0 => EcLevel::L,
                                                    1 => EcLevel::M,
                                                    2 => EcLevel::Q,
                                                    3 => EcLevel::H,
                                                    _ => EcLevel::M,
                                                };
                                            }
                                            2 => qr_module = val.clamp(1, 16),
                                            _ => {}
                                        }
                                        trace(
                                            i,
                                            format!("ESC GS y S {param} {val}"),
                                            "Star QR setting".into(),
                                        );
                                        i += 6;
                                    }
                                    b'D' if i + 7 < len => {
                                        let n = (data[i + 6] as usize)
                                            | ((data[i + 7] as usize) << 8);
                                        let start = i + 8;
                                        let end = start.saturating_add(n).min(len);
                                        qr_data = data[start..end].to_vec();
                                        trace(
                                            i,
                                            "ESC GS y D".into(),
                                            format!("Star QR data ({} bytes)", qr_data.len()),
                                        );
                                        i = end;
                                    }
                                    b'P' => {
                                        if !line.is_empty() {
                                            line.flush(
                                                &mut canvas,
                                                align,
                                                area_left,
                                                area_width,
                                                line_spacing,
                                            );
                                        }
                                        if !qr_data.is_empty() {
                                            let _ = canvas.draw_qr(
                                                &qr_data,
                                                qr_module,
                                                qr_ecc,
                                                align,
                                                area_left,
                                                area_width,
                                            );
                                            trace(
                                                i,
                                                "ESC GS y P".into(),
                                                "Star QR print".into(),
                                            );
                                        }
                                        i += 4;
                                    }
                                    _ => i += 4,
                                }
                            }
                            _ => i += 3,
                        }
                    }
                    b'i' if i + 3 < len => {
                        let n1 = data[i + 2];
                        let n2 = data[i + 3];
                        let h = if n1 >= b'0' { n1 - b'0' } else { n1 };
                        let w = if n2 >= b'0' { n2 - b'0' } else { n2 };
                        style.scale_h = (h + 1).clamp(1, 8);
                        style.scale_w = (w + 1).clamp(1, 8);
                        trace(
                            i,
                            format!("ESC i {n1} {n2}"),
                            format!("Star scale {}×{}", style.scale_w, style.scale_h),
                        );
                        i += 4;
                    }
                    b'E' => {
                        style.bold = true;
                        trace(i, "ESC E".into(), "Star bold ON".into());
                        i += 2;
                    }
                    b'F' => {
                        style.bold = false;
                        trace(i, "ESC F".into(), "Star bold OFF".into());
                        i += 2;
                    }
                    b'-' if i + 2 < len => {
                        let n = data[i + 2];
                        style.underline = if n == 0 || n == b'0' { 0 } else { 1 };
                        trace(
                            i,
                            format!("ESC - {n}"),
                            format!("Star underline {}", style.underline),
                        );
                        i += 3;
                    }
                    b'4' => {
                        style.reverse = true;
                        trace(i, "ESC 4".into(), "Star invert ON".into());
                        i += 2;
                    }
                    b'5' => {
                        style.reverse = false;
                        trace(i, "ESC 5".into(), "Star invert OFF".into());
                        i += 2;
                    }
                    b'd' if i + 2 < len => {
                        let n = data[i + 2];
                        if !line.is_empty() {
                            line.flush(&mut canvas, align, area_left, area_width, line_spacing);
                        }
                        cut_count += 1;
                        trace(i, format!("ESC d {n}"), "Star cut paper".into());
                        i += 3;
                    }
                    b'l' if i + 2 < len => {
                        let chars = data[i + 2] as usize;
                        area_left = (chars * 12).min(paper_width.saturating_sub(16));
                        i += 3;
                    }
                    b'Q' if i + 2 < len => {
                        let right_col = data[i + 2] as usize;
                        let right_px = (right_col * 12).min(paper_width);
                        if right_px > area_left {
                            area_width = right_px - area_left;
                        }
                        i += 3;
                    }
                    b'z' if i + 2 < len => {
                        line_spacing = 30;
                        i += 3;
                    }
                    b'0' => {
                        line_spacing = 24;
                        i += 2;
                    }
                    b's' if i + 3 < len => i += 4,
                    b' ' | b'R' | b'$' if i + 2 < len => i += 3,
                    b'b' => {
                        // Star barcode terminated by RS (0x1E)
                        let start = i + 2;
                        i += 2;
                        while i < len && data[i] != 0x1E {
                            i += 1;
                        }
                        trace(
                            start.saturating_sub(2),
                            "ESC b".into(),
                            "Star 1D barcode".into(),
                        );
                        if i < len {
                            i += 1;
                        }
                    }
                    _ => i += 2,
                }
            }
            0x00..=0x1F => i += 1,
            b => {
                let ch = codepage.decode_byte(b);
                line.push(ch, style);
                i += 1;
            }
        }
    }

    if !line.is_empty() {
        line.flush(&mut canvas, align, area_left, area_width, line_spacing);
    }

    if raster_rows_count > 0 {
        trace(
            len,
            "b <rows>".into(),
            format!("Star Graphic raster: {raster_rows_count} row(s)"),
        );
    }

    let protocol = if is_star_graphic {
        Protocol::StarGraphic
    } else {
        Protocol::StarLine
    };

    if !canvas.has_ink() && drawer_kicks > 0 {
        return vec![RenderedJob {
            protocol: Protocol::CashDrawer,
            kind: JobKind::CashDrawer,
            summary: format!("Cash Drawer Kick ({drawer_kicks}× Star)"),
            raw: data.to_vec(),
            png: Vec::new(),
            width: 0,
            height: 0,
            ink_pixels: 0,
            cut_count,
            drawer_kicks,
            fault: None,
            commands,
            bands: Vec::new(),
        }];
    }

    if !canvas.has_ink() && status_probes > 0 {
        return vec![RenderedJob {
            protocol,
            kind: JobKind::StatusProbe,
            summary: format!("Star ASB Status Probe ({status_probes}×)"),
            raw: data.to_vec(),
            png: Vec::new(),
            width: 0,
            height: 0,
            ink_pixels: 0,
            cut_count,
            drawer_kicks,
            fault: None,
            commands,
            bands: Vec::new(),
        }];
    }

    if !canvas.has_ink() {
        return Vec::new();
    }

    let ink_pixels = canvas.ink_pixels();
    let (png, width, height) = canvas.to_png();
    let bands = canvas.bands;
    vec![RenderedJob {
        protocol,
        kind: JobKind::Receipt,
        summary: format!("Receipt {}×{} ({})", width, height, protocol.label()),
        raw: data.to_vec(),
        png,
        width,
        height,
        ink_pixels,
        cut_count,
        drawer_kicks,
        fault: None,
        commands,
        bands,
    }]
}
