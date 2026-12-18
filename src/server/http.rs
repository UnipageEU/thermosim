//! Axum HTTP server:
//! - `/` Embedded live Web UI
//! - `/cgi-bin/epos/service.cgi` Epson ePOS-Print HTTP/XML (with full CORS)
//! - `/StarWebPRNT/SendMessage` Star WebPRNT HTTP/XML (with full CORS)
//! - `/api/*` REST API + SSE live event stream + loopback test-print generator

use crate::protocol::{epos_xml, star_webprnt};
use crate::state::{AppState, CommandEntry, JobKind, PrinterStatePatch, Protocol, SseEvent};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

const INDEX_HTML: &str = include_str!("../web/index.html");

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        // Epson ePOS-Print HTTP/XML
        .route(
            "/cgi-bin/epos/service.cgi",
            post(handle_epos_print).options(handle_cors_preflight),
        )
        // Star WebPRNT HTTP/XML
        .route(
            "/StarWebPRNT/SendMessage",
            post(handle_star_webprnt).options(handle_cors_preflight),
        )
        // REST & SSE API
        .route("/api/jobs", get(api_list_jobs).delete(api_clear_jobs))
        .route("/api/jobs/{id}", get(api_get_job))
        .route("/api/jobs/{id}/image.png", get(api_get_job_image))
        .route("/api/jobs/{id}/raw", get(api_get_job_raw))
        .route(
            "/api/state",
            get(api_get_state)
                .put(api_put_state)
                .options(handle_cors_preflight),
        )
        .route("/api/events", get(api_sse_events))
        .route("/api/test-print", post(api_test_print))
        .route("/api/info", get(api_info))
        .with_state(state)
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

fn cors_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, SOAPAction, X-Requested-With"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
    headers
}

async fn handle_cors_preflight() -> Response {
    (StatusCode::NO_CONTENT, cors_headers()).into_response()
}

/// POST `/cgi-bin/epos/service.cgi` — Epson ePOS-Print SOAP/XML handler.
async fn handle_epos_print(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let ps = state.printer_state();
    if ps.latency_ms > 0 {
        tokio::time::sleep(Duration::from_millis(ps.latency_ms)).await;
    }

    let ps = state.printer_state();
    let fault_code = ps.epos_error_code();
    let soap_reply = epos_xml::build_soap_response(&ps);

    match epos_xml::parse_and_render_with_limit(&body, ps.paper_width, ps.max_band_rows) {
        Ok(jobs) => {
            for job in jobs {
                let (kind, summary, fault) = if let Some(code) = fault_code {
                    (
                        JobKind::FaultRejected,
                        format!("{} [REJECTED: {code}]", job.summary),
                        Some(code.to_string()),
                    )
                } else if let Some(ref f) = job.fault {
                    (job.kind, format!("{} [{f}]", job.summary), Some(f.clone()))
                } else {
                    (job.kind, job.summary, None)
                };
                state.push_job(
                    job.protocol,
                    "HTTP /cgi-bin/epos/service.cgi".to_string(),
                    kind,
                    summary,
                    job.raw,
                    job.png,
                    job.width,
                    job.height,
                    job.ink_pixels,
                    job.cut_count,
                    job.drawer_kicks,
                    fault,
                    job.commands,
                    job.bands,
                );
            }
        }
        Err(err) => {
            state.push_job(
                Protocol::EpsonEpos,
                "HTTP /cgi-bin/epos/service.cgi".to_string(),
                JobKind::FaultRejected,
                format!("ePOS XML error: {err}"),
                body.to_vec(),
                Vec::new(),
                0,
                0,
                0,
                0,
                0,
                Some(err),
                vec![CommandEntry {
                    offset: 0,
                    code: "ERROR".into(),
                    description: "Failed to parse ePOS XML".into(),
                }],
                Vec::new(),
            );
        }
    }

    let mut headers = cors_headers();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=utf-8"),
    );
    (StatusCode::OK, headers, soap_reply).into_response()
}

/// POST `/StarWebPRNT/SendMessage` — Star WebPRNT HTTP XML handler.
async fn handle_star_webprnt(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let ps = state.printer_state();
    if ps.latency_ms > 0 {
        tokio::time::sleep(Duration::from_millis(ps.latency_ms)).await;
    }

    let ps = state.printer_state();
    let fault_code = ps.epos_error_code();
    let xml_reply = star_webprnt::build_response(&ps);

    match star_webprnt::parse_and_render(&body, ps.paper_width) {
        Ok(jobs) => {
            for job in jobs {
                let (kind, summary, fault) = if let Some(code) = fault_code {
                    (
                        JobKind::FaultRejected,
                        format!("{} [REJECTED: {code}]", job.summary),
                        Some(code.to_string()),
                    )
                } else {
                    (job.kind, job.summary, None)
                };
                state.push_job(
                    job.protocol,
                    "HTTP /StarWebPRNT/SendMessage".to_string(),
                    kind,
                    summary,
                    job.raw,
                    job.png,
                    job.width,
                    job.height,
                    job.ink_pixels,
                    job.cut_count,
                    job.drawer_kicks,
                    fault,
                    job.commands,
                    job.bands,
                );
            }
        }
        Err(err) => {
            state.push_job(
                Protocol::StarWebPrnt,
                "HTTP /StarWebPRNT/SendMessage".to_string(),
                JobKind::FaultRejected,
                format!("Star WebPRNT XML error: {err}"),
                body.to_vec(),
                Vec::new(),
                0,
                0,
                0,
                0,
                0,
                Some(err),
                vec![CommandEntry {
                    offset: 0,
                    code: "ERROR".into(),
                    description: "Failed to parse Star WebPRNT XML".into(),
                }],
                Vec::new(),
            );
        }
    }

    let mut headers = cors_headers();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=utf-8"),
    );
    (StatusCode::OK, headers, xml_reply).into_response()
}

async fn api_list_jobs(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (cors_headers(), Json(state.list_jobs()))
}

async fn api_clear_jobs(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    state.clear_jobs();
    (StatusCode::NO_CONTENT, cors_headers())
}

async fn api_get_job(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.get_job(id) {
        Some(job) => (cors_headers(), Json(job.to_detail())).into_response(),
        None => (StatusCode::NOT_FOUND, cors_headers(), "Job not found").into_response(),
    }
}

async fn api_get_job_image(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.get_job(id) {
        Some(job) if !job.png.is_empty() => {
            let mut headers = cors_headers();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            );
            (StatusCode::OK, headers, job.png).into_response()
        }
        Some(_) => (StatusCode::NO_CONTENT, cors_headers()).into_response(),
        None => (StatusCode::NOT_FOUND, cors_headers(), "Job not found").into_response(),
    }
}

async fn api_get_job_raw(State(state): State<Arc<AppState>>, Path(id): Path<u64>) -> Response {
    match state.get_job(id) {
        Some(job) => {
            let mut headers = cors_headers();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            if let Ok(cd) =
                HeaderValue::from_str(&format!("attachment; filename=\"thermosim-job-{id}.bin\""))
            {
                headers.insert(header::CONTENT_DISPOSITION, cd);
            }
            (StatusCode::OK, headers, job.raw).into_response()
        }
        None => (StatusCode::NOT_FOUND, cors_headers(), "Job not found").into_response(),
    }
}

async fn api_get_state(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (cors_headers(), Json(state.printer_state()))
}

async fn api_put_state(
    State(state): State<Arc<AppState>>,
    Json(patch): Json<PrinterStatePatch>,
) -> impl IntoResponse {
    let updated = state.update_printer_state(patch);
    (cors_headers(), Json(updated))
}

async fn api_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let ep = &state.endpoints;
    (
        cors_headers(),
        Json(serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "bind": ep.bind,
            "tcp_port": ep.tcp_port,
            "star_port": ep.star_port,
            "http_port": ep.http_port,
        })),
    )
}

async fn api_sse_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial = SseEvent::StateChanged {
        state: state.printer_state(),
    };
    let rx = state.subscribe();

    let init_stream = futures_util::stream::once(async move {
        let json = serde_json::to_string(&initial).unwrap_or_default();
        Ok::<Event, Infallible>(Event::default().event("message").data(json))
    });

    let live_stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(ev) => {
            let json = serde_json::to_string(&ev).unwrap_or_default();
            Some(Ok::<Event, Infallible>(
                Event::default().event("message").data(json),
            ))
        }
        Err(_) => None,
    });

    Sse::new(init_stream.chain(live_stream)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

#[derive(Debug, Deserialize)]
struct TestPrintRequest {
    kind: String,
}

/// POST `/api/test-print` — sends a real loopback job through the actual local TCP or HTTP server!
async fn api_test_print(
    State(state): State<Arc<AppState>>,
    Json(req): Json<TestPrintRequest>,
) -> Response {
    let tcp_port = state.endpoints.tcp_port;
    let star_port = state.endpoints.star_port.unwrap_or(tcp_port);
    let http_port = state.endpoints.http_port;

    let result: Result<String, String> = match req.kind.as_str() {
        "escpos" => send_loopback_tcp(tcp_port, &sample_escpos_receipt()).await,
        "star_graphic" => send_loopback_tcp(star_port, &sample_star_graphic_receipt()).await,
        "star_line" => send_loopback_tcp(star_port, &sample_star_line_receipt()).await,
        "drawer" => send_loopback_tcp(tcp_port, &sample_escpos_drawer()).await,
        "epos" => {
            send_loopback_http(
                http_port,
                "/cgi-bin/epos/service.cgi?devid=local_printer&timeout=10000",
                &sample_epos_soap(),
            )
            .await
        }
        "star_webprnt" => {
            send_loopback_http(
                http_port,
                "/StarWebPRNT/SendMessage",
                &sample_star_webprnt_xml(),
            )
            .await
        }
        other => Err(format!("Unknown test-print kind: {other}")),
    };

    match result {
        Ok(detail) => (
            StatusCode::OK,
            cors_headers(),
            Json(serde_json::json!({ "ok": true, "detail": detail })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            cors_headers(),
            Json(serde_json::json!({ "ok": false, "error": err })),
        )
            .into_response(),
    }
}

async fn send_loopback_tcp(port: u16, payload: &[u8]) -> Result<String, String> {
    let mut sock = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("TCP connect 127.0.0.1:{port} failed: {e}"))?;
    sock.write_all(payload)
        .await
        .map_err(|e| format!("TCP write failed: {e}"))?;
    sock.flush()
        .await
        .map_err(|e| format!("TCP flush failed: {e}"))?;

    // Read status reply (if protocol sends one) with short timeout
    let mut reply = [0u8; 32];
    let n = tokio::time::timeout(Duration::from_millis(300), sock.read(&mut reply))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    let _ = sock.shutdown().await;

    Ok(format!(
        "Sent {} bytes to TCP 127.0.0.1:{port} (reply: {})",
        payload.len(),
        if n > 0 {
            hex::encode(&reply[..n])
        } else {
            "none".into()
        }
    ))
}

async fn send_loopback_http(port: u16, path: &str, body: &str) -> Result<String, String> {
    let mut sock = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("HTTP connect 127.0.0.1:{port} failed: {e}"))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: text/xml; charset=utf-8\r\nSOAPAction: \"\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("HTTP write failed: {e}"))?;
    let mut resp = Vec::new();
    let _ = sock.read_to_end(&mut resp).await;
    let first_line = String::from_utf8_lossy(&resp)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok(format!("POST http://127.0.0.1:{port}{path} -> {first_line}"))
}

fn sample_escpos_receipt() -> Vec<u8> {
    let mut b = Vec::new();
    // Init + CP1252 (0x10)
    b.extend_from_slice(b"\x1b@\x1bt\x10");
    // Center + Double size + Bold
    b.extend_from_slice(b"\x1ba\x01\x1d!\x11\x1bE\x01THERMOSIM CAFE\n");
    b.extend_from_slice(b"\x1d!\x00\x1bE\x00Rue du Chocolat 42, Bruxelles\n");
    b.extend_from_slice(b"Tel: +32 2 555 01 99\n");
    // Horizontal rule
    b.extend_from_slice(b"\x1ba\x00------------------------------------------------\n");
    // Items with CP1252 euro & accents: 0x80 = €, 0xE9 = é, 0xE8 = è, 0xE0 = à
    b.extend_from_slice(b"2x Caf\xe9 Cr\xe8me                           \x80 7.60\n");
    b.extend_from_slice(b"1x Cr\xe8me Br\xfbl\xe9e                         \x80 6.50\n");
    b.extend_from_slice(b"1x Croissant au Beurre                  \x80 2.40\n");
    b.extend_from_slice(b"------------------------------------------------\n");
    b.extend_from_slice(b"\x1bE\x01\x1d!\x01TOTAL TTC                              \x80 16.50\n");
    b.extend_from_slice(b"\x1d!\x00\x1bE\x00TVA 12% incl.                           \x80  1.77\n\n");
    // Reverse banner
    b.extend_from_slice(b"\x1ba\x01\x1dB\x01  PAID BY CONTACTLESS CARD  \x1dB\x00\n\n");
    // QR Code (GS ( k)
    let qr_data = b"https://github.com/thermosim/thermosim";
    b.extend_from_slice(b"\x1d(k\x04\x001A2\x00"); // model 2
    b.extend_from_slice(b"\x1d(k\x03\x001C\x05"); // module size 5
    b.extend_from_slice(b"\x1d(k\x03\x001E1"); // ECC M
    let p_len = (qr_data.len() + 3) as u16;
    b.extend_from_slice(&[0x1D, b'(', b'k', (p_len & 0xFF) as u8, (p_len >> 8) as u8, 49, 80, 48]);
    b.extend_from_slice(qr_data);
    b.extend_from_slice(b"\x1d(k\x03\x001Q0"); // print QR
    b.extend_from_slice(b"\nMerci et \xe0 bient\xf4t!\n\n");
    // Cut + GS r 1 status query
    b.extend_from_slice(b"\x1dVB\x00\x1dr1");
    b
}

fn sample_escpos_drawer() -> Vec<u8> {
    // ESC @ + ESC p 0 25 120 + GS r 1
    b"\x1b@\x1bp\x00\x19\x78\x1dr1".to_vec()
}

fn sample_epos_soap() -> String {
    r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Body>
    <epos-print xmlns="http://www.epson-pos.com/schemas/2011/03/epos-print">
      <text align="center" dw="true" dh="true" em="true">EPSON ePOS TEST&#10;</text>
      <text dw="false" dh="false" em="false">HTTP XML /cgi-bin/epos/service.cgi&#10;</text>
      <text align="left">------------------------------------------------&#10;</text>
      <text>1x Espresso Double                     €  3.50&#10;</text>
      <text>1x Pastel de Nata                      €  2.90&#10;</text>
      <text>------------------------------------------------&#10;</text>
      <text em="true" align="right">TOTAL: € 6.40&#10;</text>
      <feed line="1"/>
      <text align="center" reverse="true"> ePOS-Print XML OK </text>
      <feed line="2"/>
      <symbol type="qrcode_model_2" level="level_m" width="5">https://thermosim.local/epos-test</symbol>
      <cut type="feed"/>
    </epos-print>
  </s:Body>
</s:Envelope>"#
        .to_string()
}

fn sample_star_graphic_receipt() -> Vec<u8> {
    let mut b = Vec::new();
    // Exact receiptline stargraphic open sequence
    b.extend_from_slice(b"\x1b\x1ea\x00\x1b*rA\x1b*rP0\x00");
    // Feed 16 dots
    b.extend_from_slice(b"\x1b*rY16\x00");
    // Draw a crisp 384px wide (48 bytes) geometric Star Graphic test banner + checkerboard + stripes
    let row_bytes = 48usize;
    let margin_bytes = 12usize; // center 384px in 576px (12*8=96px left margin)
    let total_bytes = margin_bytes + row_bytes;
    let total_rows = 120usize;
    for y in 0..total_rows {
        b.push(b'b');
        b.push((total_bytes & 0xFF) as u8);
        b.push((total_bytes >> 8) as u8);
        for _ in 0..margin_bytes {
            b.push(0x00);
        }
        for x in 0..row_bytes {
            let border = y < 6 || y >= total_rows - 6 || x == 0 || x == row_bytes - 1;
            let checker = ((y / 12) + (x / 2)) % 2 == 0;
            let stripe = y >= 48 && y < 72;
            let byte = if border {
                0xFF
            } else if stripe {
                if (x + y) % 4 < 2 { 0xFF } else { 0x00 }
            } else if checker {
                0xF0
            } else {
                0x0F
            };
            b.push(byte);
        }
    }
    b.extend_from_slice(b"\x1b*rY24\x00");
    // Cut + exit raster + Star ASB status query
    b.extend_from_slice(b"\x1b\x0c\x00\x1b*rB\x1b\x06\x01");
    b
}

fn sample_star_line_receipt() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"\x1b@\x1b\x1ea\x00\x1b\x1dt\x20");
    b.extend_from_slice(b"\x1b\x1da\x01\x1bi\x01\x01\x1bESTAR LINE TEST\n");
    b.extend_from_slice(b"\x1bi\x00\x00\x1bFStarPRNT / TSP100 Compatible\n");
    b.extend_from_slice(b"\x1b\x1da\x00------------------------------------------------\n");
    b.extend_from_slice(b"1x Burger Maison                       \x80 14.50\n");
    b.extend_from_slice(b"1x Frites Belges                       \x80  4.20\n");
    b.extend_from_slice(b"\x1b4  STAR INVERTED TOTAL: \x80 18.70  \x1b5\n\n");
    b.extend_from_slice(b"\x1bd3\x1b\x1d\x03\x01\x00\x00");
    b
}

fn sample_star_webprnt_xml() -> String {
    r#"<?xml version="1.0" encoding="utf-8"?>
<StarWebPrintRequest>
  <root>
    <alignment position="center"/>
    <text emphasis="true" width="2" height="2">STAR WEBPRNT&#10;</text>
    <text emphasis="false" width="1" height="1">/StarWebPRNT/SendMessage&#10;</text>
    <alignment position="left"/>
    <text>------------------------------------------------&#10;</text>
    <text>1x Matcha Latte                        €  4.80&#10;</text>
    <text>1x Cheesecake                          €  5.50&#10;</text>
    <text emphasis="true">TOTAL:                                 € 10.30&#10;</text>
    <feed line="1"/>
    <cutpaper feed="true" type="partial"/>
  </root>
</StarWebPrintRequest>"#
        .to_string()
}
