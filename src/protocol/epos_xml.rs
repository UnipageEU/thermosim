//! Epson ePOS-Print HTTP/XML (`/cgi-bin/epos/service.cgi`) parser and SOAP response builder.

use crate::canvas::{Alignment, LineBuffer, TextStyle, ThermalCanvas};
use crate::protocol::{escpos, RenderedJob};
use crate::state::{CommandEntry, JobKind, PrinterState, Protocol};
use base64::Engine;
use qrcode::EcLevel;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;

/// Build a compliant Epson ePOS-Print SOAP XML response reflecting live printer state.
pub fn build_soap_response(state: &PrinterState) -> String {
    let status = state.epos_status_bits();
    match state.epos_error_code() {
        None => format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><response success=\"true\" code=\"\" status=\"{status}\" battery=\"0\" xmlns=\"http://www.epson-pos.com/schemas/2011/03/epos-print\" /></s:Body></s:Envelope>"
        ),
        Some(code) => format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><response success=\"false\" code=\"{code}\" status=\"{status}\" battery=\"0\" xmlns=\"http://www.epson-pos.com/schemas/2011/03/epos-print\" /></s:Body></s:Envelope>"
        ),
    }
}

/// Parse an Epson ePOS-Print XML/SOAP request body and render into `RenderedJob`(s).
pub fn parse_and_render(xml_bytes: &[u8], paper_width: usize) -> Result<Vec<RenderedJob>, String> {
    parse_and_render_with_limit(xml_bytes, paper_width, 0)
}

/// Same as `parse_and_render`, forwarding an optional `max_band_rows` firmware buffer cap.
pub fn parse_and_render_with_limit(
    xml_bytes: &[u8],
    paper_width: usize,
    max_band_rows: u32,
) -> Result<Vec<RenderedJob>, String> {
    let xml = String::from_utf8_lossy(xml_bytes);
    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(false);

    let mut hex_commands: Vec<u8> = Vec::new();
    let mut has_native_tags = false;
    let mut has_epos_print = false;

    // Native XML VM state
    let mut canvas = ThermalCanvas::new(paper_width);
    let mut line = LineBuffer::new();
    let mut style = TextStyle::default();
    let mut align = Alignment::Left;
    let mut cut_count = 0usize;
    let mut drawer_kicks = 0usize;
    let mut commands: Vec<CommandEntry> = Vec::new();

    let mut current_tag: Option<(String, HashMap<String, String>)> = None;
    let mut current_text = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                let attrs = collect_attrs(&e);
                if name == "epos-print" {
                    has_epos_print = true;
                } else if matches!(
                    name.as_str(),
                    "command" | "text" | "image" | "symbol" | "barcode"
                ) {
                    if name != "command" {
                        has_native_tags = true;
                    }
                    current_tag = Some((name, attrs));
                    current_text.clear();
                } else {
                    handle_self_closing_tag(
                        &name,
                        &attrs,
                        &mut canvas,
                        &mut line,
                        &mut style,
                        &mut align,
                        &mut cut_count,
                        &mut drawer_kicks,
                        &mut commands,
                        &mut has_native_tags,
                    );
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                let attrs = collect_attrs(&e);
                if name == "epos-print" {
                    has_epos_print = true;
                } else {
                    handle_self_closing_tag(
                        &name,
                        &attrs,
                        &mut canvas,
                        &mut line,
                        &mut style,
                        &mut align,
                        &mut cut_count,
                        &mut drawer_kicks,
                        &mut commands,
                        &mut has_native_tags,
                    );
                }
            }
            Ok(Event::Text(e)) => {
                if current_tag.is_some() {
                    if let Ok(t) = e.unescape() {
                        current_text.push_str(&t);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if current_tag.is_some() {
                    current_text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                if let Some((open_name, attrs)) = current_tag.take() {
                    if open_name == name {
                        match name.as_str() {
                            "command" => {
                                let cleaned: String = current_text
                                    .chars()
                                    .filter(|c| !c.is_whitespace())
                                    .collect();
                                let decoded = hex::decode(&cleaned)
                                    .map_err(|err| format!("Invalid <command> hex: {err}"))?;
                                hex_commands.extend_from_slice(&decoded);
                            }
                            "text" => {
                                apply_text_attrs(&attrs, &mut style, &mut align);
                                // Normalize XML &#10; / \n
                                let text = current_text.replace("\r\n", "\n");
                                let preview = text.trim().chars().take(48).collect::<String>();
                                commands.push(CommandEntry {
                                    offset: commands.len(),
                                    code: "<text>".into(),
                                    description: format!("ePOS text ({align:?}): {preview:?}"),
                                });
                                for ch in text.chars() {
                                    if ch == '\n' {
                                        line.flush(&mut canvas, align, 0, paper_width, 30);
                                    } else {
                                        line.push(ch, style);
                                    }
                                }
                            }
                            "image" => {
                                if !line.is_empty() {
                                    line.flush(&mut canvas, align, 0, paper_width, 30);
                                }
                                let w = attrs
                                    .get("width")
                                    .and_then(|v| v.parse::<usize>().ok())
                                    .unwrap_or(0);
                                let h = attrs
                                    .get("height")
                                    .and_then(|v| v.parse::<usize>().ok())
                                    .unwrap_or(0);
                                let cleaned: String = current_text
                                    .chars()
                                    .filter(|c| !c.is_whitespace())
                                    .collect();
                                if let Ok(raw_img) =
                                    base64::engine::general_purpose::STANDARD.decode(&cleaned)
                                {
                                    if raw_img.starts_with(b"\x89PNG\r\n\x1a\n") {
                                        render_png_bytes(&mut canvas, &raw_img, align);
                                        commands.push(CommandEntry {
                                            offset: commands.len(),
                                            code: "<image>".into(),
                                            description: "ePOS PNG image".into(),
                                        });
                                    } else if w > 0 && h > 0 {
                                        let bytes_per_row = w.div_ceil(8);
                                        let dst_x = match align {
                                            Alignment::Left => 0,
                                            Alignment::Center => {
                                                paper_width.saturating_sub(w) / 2
                                            }
                                            Alignment::Right => paper_width.saturating_sub(w),
                                        };
                                        let dst_y = canvas.cursor_y;
                                        canvas.blit_raster(
                                            dst_x,
                                            dst_y,
                                            w,
                                            h,
                                            bytes_per_row,
                                            &raw_img,
                                            1,
                                            1,
                                        );
                                        canvas.record_band(
                                            dst_y,
                                            w,
                                            h,
                                            raw_img.len(),
                                            "ePOS <image>",
                                        );
                                        canvas.advance_y(h);
                                        commands.push(CommandEntry {
                                            offset: commands.len(),
                                            code: "<image>".into(),
                                            description: format!("ePOS raster image {w}×{h}"),
                                        });
                                    }
                                }
                            }
                            "symbol" => {
                                if !line.is_empty() {
                                    line.flush(&mut canvas, align, 0, paper_width, 30);
                                }
                                let module = attrs
                                    .get("width")
                                    .and_then(|v| v.parse::<u8>().ok())
                                    .unwrap_or(4);
                                let ecc = match attrs.get("level").map(String::as_str) {
                                    Some("level_l") => EcLevel::L,
                                    Some("level_q") => EcLevel::Q,
                                    Some("level_h") => EcLevel::H,
                                    _ => EcLevel::M,
                                };
                                let payload = current_text.as_bytes();
                                if !payload.is_empty() {
                                    let _ = canvas.draw_qr(
                                        payload,
                                        module,
                                        ecc,
                                        align,
                                        0,
                                        paper_width,
                                    );
                                    commands.push(CommandEntry {
                                        offset: commands.len(),
                                        code: "<symbol>".into(),
                                        description: format!(
                                            "ePOS QR code ({} bytes)",
                                            payload.len()
                                        ),
                                    });
                                }
                            }
                            "barcode" => {
                                if !line.is_empty() {
                                    line.flush(&mut canvas, align, 0, paper_width, 30);
                                }
                                let text = current_text.trim().to_string();
                                for ch in text.chars() {
                                    line.push(ch, style);
                                }
                                line.flush(&mut canvas, align, 0, paper_width, 30);
                                commands.push(CommandEntry {
                                    offset: commands.len(),
                                    code: "<barcode>".into(),
                                    description: format!("ePOS barcode: {text}"),
                                });
                            }
                            _ => {}
                        }
                    } else {
                        current_tag = Some((open_name, attrs));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML parse error: {e}")),
            _ => {}
        }
        buf.clear();
    }

    // Pure `<command>HEX</command>` envelope (raw ESC/POS pass-through over ePOS SOAP).
    if !hex_commands.is_empty() && !has_native_tags {
        let mut jobs = escpos::parse_and_render_with_limit(
            &hex_commands,
            paper_width,
            Protocol::EpsonEpos,
            max_band_rows,
        );
        // Preserve raw XML or decoded bytes? Storing decoded ESC/POS bytes makes raw hex super useful!
        if jobs.is_empty() {
            jobs.push(RenderedJob {
                protocol: Protocol::EpsonEpos,
                kind: JobKind::StatusProbe,
                summary: "Epson ePOS status/empty command".into(),
                raw: hex_commands,
                png: Vec::new(),
                width: 0,
                height: 0,
                ink_pixels: 0,
                cut_count: 0,
                drawer_kicks: 0,
                fault: None,
                commands: vec![CommandEntry {
                    offset: 0,
                    code: "<epos-print>".into(),
                    description: "Empty or status-only ePOS command".into(),
                }],
                bands: Vec::new(),
            });
        }
        return Ok(jobs);
    }

    // Native XML tags (possibly alongside <command>)
    if !line.is_empty() {
        line.flush(&mut canvas, align, 0, paper_width, 30);
    }

    let mut jobs = Vec::new();
    if !hex_commands.is_empty() {
        jobs.extend(escpos::parse_and_render_with_limit(
            &hex_commands,
            paper_width,
            Protocol::EpsonEpos,
            max_band_rows,
        ));
    }

    if !canvas.has_ink() && drawer_kicks > 0 {
        jobs.push(RenderedJob {
            protocol: Protocol::CashDrawer,
            kind: JobKind::CashDrawer,
            summary: format!("Cash Drawer Kick ({drawer_kicks}× ePOS <pulse>)"),
            raw: xml_bytes.to_vec(),
            png: Vec::new(),
            width: 0,
            height: 0,
            ink_pixels: 0,
            cut_count,
            drawer_kicks,
            fault: None,
            commands,
            bands: Vec::new(),
        });
    } else if canvas.has_ink() {
        let ink_pixels = canvas.ink_pixels();
        let (png, width, height) = canvas.to_png();
        let bands = canvas.bands;
        jobs.push(RenderedJob {
            protocol: Protocol::EpsonEpos,
            kind: JobKind::Receipt,
            summary: format!("Receipt {}×{} (Epson ePOS XML)", width, height),
            raw: xml_bytes.to_vec(),
            png,
            width,
            height,
            ink_pixels,
            cut_count,
            drawer_kicks,
            fault: None,
            commands,
            bands,
        });
    } else if has_epos_print {
        // Empty `<epos-print/>` probe (commonly used to check printer online/cover/paper status!)
        jobs.push(RenderedJob {
            protocol: Protocol::EpsonEpos,
            kind: JobKind::StatusProbe,
            summary: "Epson ePOS Status Probe".into(),
            raw: xml_bytes.to_vec(),
            png: Vec::new(),
            width: 0,
            height: 0,
            ink_pixels: 0,
            cut_count: 0,
            drawer_kicks: 0,
            fault: None,
            commands: vec![CommandEntry {
                offset: 0,
                code: "<epos-print/>".into(),
                description: "ePOS status check probe".into(),
            }],
            bands: Vec::new(),
        });
    }

    Ok(jobs)
}

#[allow(clippy::too_many_arguments)]
fn handle_self_closing_tag(
    name: &str,
    attrs: &HashMap<String, String>,
    canvas: &mut ThermalCanvas,
    line: &mut LineBuffer,
    style: &mut TextStyle,
    align: &mut Alignment,
    cut_count: &mut usize,
    drawer_kicks: &mut usize,
    commands: &mut Vec<CommandEntry>,
    has_native_tags: &mut bool,
) {
    match name {
        "text" => {
            *has_native_tags = true;
            apply_text_attrs(attrs, style, align);
        }
        "feed" => {
            *has_native_tags = true;
            if !line.is_empty() {
                line.flush(canvas, *align, 0, canvas.width, 30);
            }
            if let Some(unit) = attrs.get("unit").and_then(|v| v.parse::<usize>().ok()) {
                canvas.advance_y(unit);
                commands.push(CommandEntry {
                    offset: commands.len(),
                    code: "<feed>".into(),
                    description: format!("Feed {unit} dots"),
                });
            } else {
                let lines = attrs
                    .get("line")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                canvas.advance_y(lines * 30);
                commands.push(CommandEntry {
                    offset: commands.len(),
                    code: "<feed>".into(),
                    description: format!("Feed {lines} line(s)"),
                });
            }
        }
        "cut" => {
            *has_native_tags = true;
            if !line.is_empty() {
                line.flush(canvas, *align, 0, canvas.width, 30);
            }
            *cut_count += 1;
            let kind = attrs.get("type").map(String::as_str).unwrap_or("feed");
            commands.push(CommandEntry {
                offset: commands.len(),
                code: "<cut>".into(),
                description: format!("Cut paper ({kind})"),
            });
        }
        "pulse" => {
            *has_native_tags = true;
            *drawer_kicks += 1;
            let drawer = attrs.get("drawer").map(String::as_str).unwrap_or("drawer_1");
            let time = attrs.get("time").map(String::as_str).unwrap_or("pulse_100");
            commands.push(CommandEntry {
                offset: commands.len(),
                code: "<pulse>".into(),
                description: format!("Cash drawer kick ({drawer}, {time})"),
            });
        }
        _ => {}
    }
}

fn apply_text_attrs(
    attrs: &HashMap<String, String>,
    style: &mut TextStyle,
    align: &mut Alignment,
) {
    if let Some(a) = attrs.get("align") {
        *align = match a.as_str() {
            "center" => Alignment::Center,
            "right" => Alignment::Right,
            _ => Alignment::Left,
        };
    }
    if let Some(f) = attrs.get("font") {
        style.font_b = f == "font_b";
    }
    if let Some(v) = attrs.get("dw") {
        style.scale_w = if v == "true" || v == "1" { 2 } else { 1 };
    }
    if let Some(v) = attrs.get("dh") {
        style.scale_h = if v == "true" || v == "1" { 2 } else { 1 };
    }
    if let Some(v) = attrs.get("width").and_then(|s| s.parse::<u8>().ok()) {
        style.scale_w = v.clamp(1, 8);
    }
    if let Some(v) = attrs.get("height").and_then(|s| s.parse::<u8>().ok()) {
        style.scale_h = v.clamp(1, 8);
    }
    if let Some(v) = attrs.get("em") {
        style.bold = v == "true" || v == "1";
    }
    if let Some(v) = attrs.get("ul") {
        style.underline = if v == "true" || v == "1" { 1 } else { 0 };
    }
    if let Some(v) = attrs.get("reverse") {
        style.reverse = v == "true" || v == "1";
    }
}

pub(crate) fn render_png_bytes(canvas: &mut ThermalCanvas, png_bytes: &[u8], align: Alignment) {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let Ok(mut reader) = decoder.read_info() else {
        return;
    };
    let mut img_buf = vec![0; reader.output_buffer_size()];
    let Ok(info) = reader.next_frame(&mut img_buf) else {
        return;
    };
    let w = info.width as usize;
    let h = info.height as usize;
    let dst_x = match align {
        Alignment::Left => 0,
        Alignment::Center => canvas.width.saturating_sub(w) / 2,
        Alignment::Right => canvas.width.saturating_sub(w),
    };
    let dst_y = canvas.cursor_y;
    canvas.ensure_height(dst_y + h);

    let bpp = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        _ => return,
    };

    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * bpp;
            if idx + bpp > img_buf.len() {
                break;
            }
            let (luma, alpha) = match bpp {
                1 => (img_buf[idx] as u32, 255u32),
                2 => (img_buf[idx] as u32, img_buf[idx + 1] as u32),
                3 => (
                    (img_buf[idx] as u32 * 77
                        + img_buf[idx + 1] as u32 * 150
                        + img_buf[idx + 2] as u32 * 29)
                        >> 8,
                    255u32,
                ),
                4 => (
                    (img_buf[idx] as u32 * 77
                        + img_buf[idx + 1] as u32 * 150
                        + img_buf[idx + 2] as u32 * 29)
                        >> 8,
                    img_buf[idx + 3] as u32,
                ),
                _ => (255, 0),
            };
            if alpha >= 128 && luma < 140 {
                canvas.set_pixel(dst_x + x, dst_y + y, true);
            }
        }
    }
    canvas.advance_y(h);
}

pub(crate) fn local_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_ascii_lowercase()
}

pub(crate) fn collect_attrs(e: &quick_xml::events::BytesStart<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for attr in e.attributes().flatten() {
        let key = local_name(attr.key.as_ref());
        if let Ok(val) = attr.unescape_value() {
            map.insert(key, val.into_owned());
        }
    }
    map
}
