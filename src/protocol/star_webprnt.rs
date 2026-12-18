//! Star WebPRNT HTTP (`/StarWebPRNT/SendMessage`) XML parser and response builder.

use crate::canvas::{Alignment, LineBuffer, TextStyle, ThermalCanvas};
use crate::protocol::epos_xml::{collect_attrs, local_name, render_png_bytes};
use crate::protocol::{star, RenderedJob};
use crate::state::{CommandEntry, JobKind, PrinterState, Protocol};
use base64::Engine;
use qrcode::EcLevel;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;

/// Build a compliant `<StarWebPrintResponse>` XML reply reflecting live printer state.
pub fn build_response(state: &PrinterState) -> String {
    let asb_hex = hex::encode(state.star_asb_frame());
    let (ok, code) = if !state.online {
        ("false", "1001")
    } else if state.cover_open {
        ("false", "1002")
    } else if state.paper_empty {
        ("false", "1003")
    } else {
        ("true", "0")
    };

    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><StarWebPrintResponse><success>{ok}</success><code>{code}</code><status>{asb_hex}</status></StarWebPrintResponse>"
    )
}

/// Parse a Star WebPRNT XML payload (`<StarWebPrintRequest>` or `<root>`) and render into jobs.
pub fn parse_and_render(xml_bytes: &[u8], paper_width: usize) -> Result<Vec<RenderedJob>, String> {
    let xml = String::from_utf8_lossy(xml_bytes);
    // Star WebPRNT JS SDK sometimes nests `<request>` containing escaped XML (`&lt;text ...&gt;`)
    let inner_xml = extract_escaped_request(&xml).unwrap_or_else(|| xml.into_owned());

    let mut reader = Reader::from_str(&inner_xml);
    reader.config_mut().trim_text(false);

    let mut canvas = ThermalCanvas::new(paper_width);
    let mut line = LineBuffer::new();
    let mut style = TextStyle::default();
    let mut align = Alignment::Left;
    let mut cut_count = 0usize;
    let mut drawer_kicks = 0usize;
    let mut commands: Vec<CommandEntry> = Vec::new();
    let mut raw_chunks: Vec<u8> = Vec::new();

    let mut current_tag: Option<(String, HashMap<String, String>)> = None;
    let mut current_text = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                let attrs = collect_attrs(&e);
                if matches!(name.as_str(), "text" | "bitimage" | "raw" | "qrcode") {
                    current_tag = Some((name, attrs));
                    current_text.clear();
                } else {
                    handle_star_tag(
                        &name,
                        &attrs,
                        &mut canvas,
                        &mut line,
                        &mut style,
                        &mut align,
                        &mut cut_count,
                        &mut drawer_kicks,
                        &mut commands,
                    );
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                let attrs = collect_attrs(&e);
                handle_star_tag(
                    &name,
                    &attrs,
                    &mut canvas,
                    &mut line,
                    &mut style,
                    &mut align,
                    &mut cut_count,
                    &mut drawer_kicks,
                    &mut commands,
                );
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
                            "text" => {
                                apply_star_text_attrs(&attrs, &mut style, &mut align);
                                let body = attrs
                                    .get("data")
                                    .cloned()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| current_text.clone());
                                render_star_text(
                                    &body,
                                    &mut canvas,
                                    &mut line,
                                    style,
                                    align,
                                    &mut commands,
                                );
                            }
                            "bitimage" => {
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
                                let x = attrs
                                    .get("x")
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
                                    } else if w > 0 && h > 0 {
                                        let bpr = w.div_ceil(8);
                                        let dst_y = canvas.cursor_y;
                                        canvas.blit_raster(x, dst_y, w, h, bpr, &raw_img, 1, 1);
                                        canvas.record_band(
                                            dst_y,
                                            w,
                                            h,
                                            raw_img.len(),
                                            "WebPRNT <bitimage>",
                                        );
                                        canvas.advance_y(h);
                                    }
                                    commands.push(CommandEntry {
                                        offset: commands.len(),
                                        code: "<bitimage>".into(),
                                        description: format!("Star WebPRNT bitimage {w}×{h}"),
                                    });
                                }
                            }
                            "raw" => {
                                let cleaned: String = current_text
                                    .chars()
                                    .filter(|c| !c.is_whitespace())
                                    .collect();
                                if let Ok(decoded) = hex::decode(&cleaned) {
                                    raw_chunks.extend_from_slice(&decoded);
                                } else if let Ok(decoded) =
                                    base64::engine::general_purpose::STANDARD.decode(&cleaned)
                                {
                                    raw_chunks.extend_from_slice(&decoded);
                                }
                            }
                            "qrcode" => {
                                if !line.is_empty() {
                                    line.flush(&mut canvas, align, 0, paper_width, 30);
                                }
                                let cell = attrs
                                    .get("cell")
                                    .and_then(|v| v.parse::<u8>().ok())
                                    .unwrap_or(4);
                                let data = attrs
                                    .get("data")
                                    .cloned()
                                    .unwrap_or_else(|| current_text.clone());
                                if !data.is_empty() {
                                    let _ = canvas.draw_qr(
                                        data.as_bytes(),
                                        cell,
                                        EcLevel::M,
                                        align,
                                        0,
                                        paper_width,
                                    );
                                    commands.push(CommandEntry {
                                        offset: commands.len(),
                                        code: "<qrcode>".into(),
                                        description: format!("Star WebPRNT QR ({} bytes)", data.len()),
                                    });
                                }
                            }
                            _ => {}
                        }
                    } else {
                        current_tag = Some((open_name, attrs));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("Star WebPRNT XML parse error: {e}")),
            _ => {}
        }
        buf.clear();
    }

    if !line.is_empty() {
        line.flush(&mut canvas, align, 0, paper_width, 30);
    }

    let mut jobs = Vec::new();
    if !raw_chunks.is_empty() {
        let mut raw_jobs = star::parse_and_render(&raw_chunks, paper_width);
        for j in &mut raw_jobs {
            j.protocol = Protocol::StarWebPrnt;
        }
        jobs.extend(raw_jobs);
    }

    if !canvas.has_ink() && drawer_kicks > 0 {
        jobs.push(RenderedJob {
            protocol: Protocol::CashDrawer,
            kind: JobKind::CashDrawer,
            summary: format!("Cash Drawer Kick ({drawer_kicks}× Star WebPRNT)"),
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
            protocol: Protocol::StarWebPrnt,
            kind: JobKind::Receipt,
            summary: format!("Receipt {}×{} (Star WebPRNT)", width, height),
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
    }

    Ok(jobs)
}

#[allow(clippy::too_many_arguments)]
fn handle_star_tag(
    name: &str,
    attrs: &HashMap<String, String>,
    canvas: &mut ThermalCanvas,
    line: &mut LineBuffer,
    style: &mut TextStyle,
    align: &mut Alignment,
    cut_count: &mut usize,
    drawer_kicks: &mut usize,
    commands: &mut Vec<CommandEntry>,
) {
    match name {
        "alignment" => {
            if let Some(pos) = attrs.get("position") {
                *align = match pos.as_str() {
                    "center" => Alignment::Center,
                    "right" => Alignment::Right,
                    _ => Alignment::Left,
                };
                commands.push(CommandEntry {
                    offset: commands.len(),
                    code: "<alignment>".into(),
                    description: format!("Align {align:?}"),
                });
            }
        }
        "text" => {
            apply_star_text_attrs(attrs, style, align);
            if let Some(data) = attrs.get("data") {
                render_star_text(data, canvas, line, *style, *align, commands);
            }
        }
        "feed" => {
            if !line.is_empty() {
                line.flush(canvas, *align, 0, canvas.width, 30);
            }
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
        "cutpaper" => {
            if !line.is_empty() {
                line.flush(canvas, *align, 0, canvas.width, 30);
            }
            *cut_count += 1;
            let kind = attrs.get("type").map(String::as_str).unwrap_or("partial");
            commands.push(CommandEntry {
                offset: commands.len(),
                code: "<cutpaper>".into(),
                description: format!("Star WebPRNT cut ({kind})"),
            });
        }
        "peripheral" => {
            *drawer_kicks += 1;
            let ch = attrs.get("channel").map(String::as_str).unwrap_or("1");
            commands.push(CommandEntry {
                offset: commands.len(),
                code: "<peripheral>".into(),
                description: format!("Star WebPRNT cash drawer pulse (channel {ch})"),
            });
        }
        _ => {}
    }
}

fn apply_star_text_attrs(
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
    if let Some(v) = attrs.get("emphasis") {
        style.bold = v == "true" || v == "1";
    }
    if let Some(v) = attrs.get("underline") {
        style.underline = if v == "true" || v == "1" { 1 } else { 0 };
    }
    if let Some(v) = attrs.get("invert") {
        style.reverse = v == "true" || v == "1";
    }
    if let Some(v) = attrs.get("width").and_then(|s| s.parse::<u8>().ok()) {
        style.scale_w = v.clamp(1, 8);
    }
    if let Some(v) = attrs.get("height").and_then(|s| s.parse::<u8>().ok()) {
        style.scale_h = v.clamp(1, 8);
    }
}

fn render_star_text(
    text: &str,
    canvas: &mut ThermalCanvas,
    line: &mut LineBuffer,
    style: TextStyle,
    align: Alignment,
    commands: &mut Vec<CommandEntry>,
) {
    let text = text.replace("\r\n", "\n");
    let preview: String = text.trim().chars().take(48).collect();
    commands.push(CommandEntry {
        offset: commands.len(),
        code: "<text>".into(),
        description: format!("Star WebPRNT text: {preview:?}"),
    });
    for ch in text.chars() {
        if ch == '\n' {
            line.flush(canvas, align, 0, canvas.width, 30);
        } else {
            line.push(ch, style);
        }
    }
}

/// If `<request>` contains HTML-escaped XML (e.g. `&lt;root&gt;...`), unescape it.
fn extract_escaped_request(xml: &str) -> Option<String> {
    let start_tag = "<request>";
    let end_tag = "</request>";
    let s = xml.find(start_tag)? + start_tag.len();
    let e = xml[s..].find(end_tag)? + s;
    let inner = xml[s..e].trim();
    if inner.contains("&lt;") {
        Some(
            inner
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&"),
        )
    } else {
        None
    }
}
