use std::sync::Arc;
use std::time::Duration;
use thermosim::protocol::escpos;
use thermosim::server::{http, tcp};
use thermosim::state::{AppState, JobKind, Protocol, ServerEndpoints};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct TestServer {
    tcp_port: u16,
    star_port: u16,
    http_port: u16,
    state: Arc<AppState>,
    _temp_dir: Option<tempfile::TempDir>,
}

async fn spawn_test_server(with_save_dir: bool) -> TestServer {
    let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_port = tcp_listener.local_addr().unwrap().port();

    let star_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let star_port = star_listener.local_addr().unwrap().port();

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();

    let temp_dir = if with_save_dir {
        Some(tempfile::tempdir().unwrap())
    } else {
        None
    };

    let state = Arc::new(AppState::new(
        576,
        50,
        temp_dir.as_ref().map(|d| d.path().to_path_buf()),
        ServerEndpoints {
            bind: "127.0.0.1".into(),
            tcp_port,
            star_port: Some(star_port),
            http_port,
        },
    ));

    let s1 = Arc::clone(&state);
    tokio::spawn(async move {
        tcp::serve_tcp(tcp_listener, s1, false).await;
    });

    let s2 = Arc::clone(&state);
    tokio::spawn(async move {
        tcp::serve_tcp(star_listener, s2, true).await;
    });

    let router = http::build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(http_listener, router).await.unwrap();
    });

    TestServer {
        tcp_port,
        star_port,
        http_port,
        state,
        _temp_dir: temp_dir,
    }
}

fn decode_png(bytes: &[u8]) -> (u32, u32, usize) {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).expect("valid PNG frame");
    let dark_pixels = buf[..info.buffer_size()].iter().filter(|&&v| v < 128).count();
    (info.width, info.height, dark_pixels)
}

#[test]
fn escpos_text_styles_codepages_and_multi_receipt_split() {
    let mut stream = Vec::new();
    // Receipt 1: CP1252 with €, é, è, ê, à, ç, ï, ô, £, ¥ + styles
    stream.extend_from_slice(b"\x1b@\x1bt\x10");
    stream.extend_from_slice(b"\x1ba\x01\x1d!\x11\x1bE\x01CAFE BRUXELLES\n");
    stream.extend_from_slice(b"\x1d!\x00\x1bE\x00\x1b-\x02Underlined\x1b-\x00 ");
    stream.extend_from_slice(b"\x1dB\x01REVERSED\x1dB\x00\n");
    stream.extend_from_slice(b"\x1bM\x01Font B small text\x1bM\x00\n");
    stream.extend_from_slice(b"\x1ba\x00\x80 12.50 Caf\xe9 Cr\xe8me \xea\xe0\xe7\xef\xf4 \xa34 \xa5100\n");
    // CP858 Euro (0xD5) + CP437
    stream.extend_from_slice(b"\x1bt\x13CP858 Euro: \xd5 9.99\n");
    stream.extend_from_slice(b"\x1bt\x00CP437 Accents: \x82 \x8a \x85 \x87\n");
    stream.extend_from_slice(b"\x1bd\x02\x1bJ\x10\x1dVB\x00\x1dr1");

    // Receipt 2 in the SAME TCP stream!
    stream.extend_from_slice(b"\x1b@\x1ba\x01SECOND RECEIPT IN STREAM\n\x1dV\x00");

    let jobs = escpos::parse_and_render(&stream, 576, Protocol::EscPosTcp);
    assert_eq!(jobs.len(), 2, "should split 2 receipts across GS V cut");

    let (w1, h1, ink1) = decode_png(&jobs[0].png);
    assert_eq!(w1, 576);
    assert!(h1 > 160);
    assert!(ink1 > 2000, "receipt 1 should have substantial text ink, got {ink1}");

    let (w2, h2, ink2) = decode_png(&jobs[1].png);
    assert_eq!(w2, 576);
    assert!(h2 >= 80);
    assert!(ink2 > 400, "receipt 2 should have text ink, got {ink2}");
}

#[test]
fn escpos_rasters_gs_v_0_gs_8_l_esc_star_and_qr() {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"\x1b@\x1ba\x01");

    // 1. GS v 0 (32px wide = 4 bytes, 16 rows, m=3 quadruple scaling => 64x32)
    stream.extend_from_slice(&[0x1D, b'v', b'0', 3, 4, 0, 16, 0]);
    stream.extend_from_slice(&vec![0xAAu8; 4 * 16]);

    // 2. GS 8 L fn=112 + GS ( L fn=50 (exact receiptline ESC/POS format!)
    let w = 64u16;
    let h = 24u16;
    let img_bytes = (w as usize / 8) * h as usize;
    let p_len = (img_bytes + 10) as u32;
    stream.extend_from_slice(b"\x1d8L");
    stream.extend_from_slice(&p_len.to_le_bytes());
    stream.extend_from_slice(&[48, 112, 48, 1, 1, 49]);
    stream.extend_from_slice(&w.to_le_bytes());
    stream.extend_from_slice(&h.to_le_bytes());
    stream.extend_from_slice(&vec![0xFFu8; img_bytes]);
    stream.extend_from_slice(&[0x1D, b'(', b'L', 2, 0, 48, 50]);

    // 3. ESC * 24-dot column bit image (m=33, 32 cols => 96 bytes)
    stream.extend_from_slice(&[0x1B, b'*', 33, 32, 0]);
    stream.extend_from_slice(&vec![0xCCu8; 32 * 3]);

    // 4. GS ( k QR Code
    let qr_payload = b"https://example.com/receipt/12345";
    stream.extend_from_slice(b"\x1d(k\x04\x001A2\x00");
    stream.extend_from_slice(b"\x1d(k\x03\x001C\x04");
    stream.extend_from_slice(b"\x1d(k\x03\x001E1");
    let pl = (qr_payload.len() + 3) as u16;
    stream.extend_from_slice(&[0x1D, b'(', b'k', (pl & 0xFF) as u8, (pl >> 8) as u8, 49, 80, 48]);
    stream.extend_from_slice(qr_payload);
    stream.extend_from_slice(b"\x1d(k\x03\x001Q0");
    stream.extend_from_slice(b"\x1dVB\x00");

    let jobs = escpos::parse_and_render(&stream, 576, Protocol::EscPosTcp);
    assert_eq!(jobs.len(), 1);
    let (w, h, ink) = decode_png(&jobs[0].png);
    assert_eq!(w, 576);
    assert!(h > 180, "expected tall receipt with 3 images + QR, got {h}");
    assert!(ink > 4000, "expected substantial ink from rasters + QR, got {ink}");
}

#[tokio::test]
async fn escpos_tcp_realtime_status_raster_safety_and_drawer() {
    let srv = spawn_test_server(false).await;
    let client = reqwest::Client::new();

    // Put literal `1D 72 01` inside a GS v 0 raster payload: must NOT trigger a premature status reply,
    // only the real `GS r 1` at the end should produce exactly 1 status byte!
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0x1B, b'@', 0x1D, b'v', b'0', 0, 4, 0, 4, 0]);
    payload.extend_from_slice(&[
        0x1D, 0x72, 0x01, 0xFF, 0x10, 0x04, 0x01, 0xAA, 0xFF, 0xFF, 0xFF, 0xFF, 0xAA, 0x55, 0xAA,
        0x55,
    ]);
    payload.extend_from_slice(b"\x1dVB\x00\x1dr1");

    let mut sock = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock.write_all(&payload).await.unwrap();
    let mut reply = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 1, "should receive exactly 1 byte for trailing GS r 1");
    assert_eq!(reply[0], 0x00, "paper OK status should be 0x00");
    drop(sock);

    // Toggle Paper Empty via REST API and verify DLE EOT 4 + GS r 1
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "paper_empty": true }))
        .send()
        .await
        .unwrap();

    let mut sock2 = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock2.write_all(b"\x10\x04\x04\x1dr1").await.unwrap();
    let mut buf = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(2), sock2.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(buf[0] & 0x60, 0x60, "DLE EOT 4 paper empty bits should be set");
    assert_eq!(buf[1] & 0x0C, 0x0C, "GS r 1 paper empty bits should be set");
    drop(sock2);

    // Reset faults and send ESC p cash drawer kick
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "paper_empty": false }))
        .send()
        .await
        .unwrap();

    let mut sock3 = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock3.write_all(b"\x1b@\x1bp\x00\x19\x78\x1dr1").await.unwrap();
    let mut b = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(2), sock3.read_exact(&mut b))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b[0], 0x00);
    drop(sock3);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let jobs = srv.state.list_jobs();
    assert!(jobs.iter().any(|j| j.kind == JobKind::CashDrawer));
}

#[tokio::test]
async fn star_graphic_star_line_drawer_and_asb_faults() {
    let srv = spawn_test_server(false).await;
    let client = reqwest::Client::new();

    // Build exact receiptline stargraphic stream
    let mut star_graphic = Vec::new();
    star_graphic.extend_from_slice(b"\x1b\x1ea\x00\x1b*rA\x1b*rP0\x00\x1b*rY12\x00");
    for _ in 0..40 {
        star_graphic.extend_from_slice(&[b'b', 32, 0]);
        star_graphic.extend_from_slice(&[0xF0u8; 32]);
    }
    star_graphic.extend_from_slice(b"\x1b\x0c\x00\x1b*rB\x1b\x06\x01");

    // 1. Ready state -> Star ASB byte[2] == 0x00
    let mut sock = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock.write_all(&star_graphic).await.unwrap();
    let mut asb = [0u8; 9];
    tokio::time::timeout(Duration::from_secs(2), sock.read_exact(&mut asb))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asb[0], 0x23);
    assert_eq!(asb[1], 0x86);
    assert_eq!(asb[2], 0x00, "Star Ready ASB byte[2] must be 0x00");
    drop(sock);

    // 2. Cover Open -> Star ASB byte[2] == 0x28 (40)
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "cover_open": true }))
        .send()
        .await
        .unwrap();
    let mut sock = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock.write_all(b"\x1b\x06\x01").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), sock.read_exact(&mut asb))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asb[2], 40, "Star Cover Open ASB byte[2] must be 40 (0x28)");
    drop(sock);

    // 3. Paper Empty -> Star ASB byte[2] == 0x08 (8)
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "cover_open": false, "paper_empty": true }))
        .send()
        .await
        .unwrap();
    let mut sock = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock.write_all(b"\x1b\x1d\x03\x01\x00\x00").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), sock.read_exact(&mut asb))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asb[2], 8, "Star Paper Empty ASB byte[2] must be 8 (0x08)");
    drop(sock);

    // 4. Dedicated --star-port with Star Line + QR + BEL cash drawer
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "paper_empty": false }))
        .send()
        .await
        .unwrap();

    let mut star_line = Vec::new();
    star_line.extend_from_slice(b"\x1b@\x1b\x1da\x01\x1bi\x01\x01\x1bESTAR LINE\n\x1bF\x1bi\x00\x00");
    star_line.extend_from_slice(b"\x1b-1Underlined\x1b-0 \x1b4INV\x1b5\n");
    star_line.extend_from_slice(b"\x1b\x1dyS\x02\x04\x1b\x1dyD\x01\x00\x0b\x00HELLO-STAR!\x1b\x1dyP");
    star_line.extend_from_slice(b"\x1bd3\x1b\x1d\x03\x01\x00\x00");

    let mut sock = TcpStream::connect(("127.0.0.1", srv.star_port))
        .await
        .unwrap();
    sock.write_all(&star_line).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), sock.read_exact(&mut asb))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asb[2], 0x00);
    drop(sock);

    // Standalone Star BEL cash drawer
    let mut sock = TcpStream::connect(("127.0.0.1", srv.tcp_port))
        .await
        .unwrap();
    sock.write_all(b"\x07").await.unwrap();
    sock.shutdown().await.unwrap();
    drop(sock);

    tokio::time::sleep(Duration::from_millis(120)).await;
    let jobs = srv.state.list_jobs();
    let sg_job = jobs.iter().find(|j| j.protocol == Protocol::StarGraphic).expect("Star Graphic job");
    assert!(sg_job.has_image && sg_job.ink_pixels > 2000);
    let sl_job = jobs.iter().find(|j| j.protocol == Protocol::StarLine && j.has_image).expect("Star Line job");
    assert!(sl_job.ink_pixels > 500);
    assert!(jobs.iter().any(|j| j.protocol == Protocol::CashDrawer));
}

#[tokio::test]
async fn epson_epos_and_star_webprnt_http_cors_and_faults() {
    let srv = spawn_test_server(false).await;
    let client = reqwest::Client::new();
    let epos_url = format!("http://127.0.0.1:{}/cgi-bin/epos/service.cgi?devid=local_printer", srv.http_port);
    let star_url = format!("http://127.0.0.1:{}/StarWebPRNT/SendMessage", srv.http_port);

    // 1. CORS preflight on ePOS
    let opt = client.request(reqwest::Method::OPTIONS, &epos_url).send().await.unwrap();
    assert_eq!(opt.status(), 204);
    assert_eq!(opt.headers().get("access-control-allow-origin").unwrap(), "*");
    assert!(opt
        .headers()
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("SOAPAction"));

    // 2. ePOS SOAP <command>HEX</command> raw ESC/POS pass-through
    let escpos_hex = hex::encode(b"\x1b@\x1ba\x01EPOS COMMAND HEX\n\x1dVB\x00");
    let soap = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><epos-print xmlns=\"http://www.epson-pos.com/schemas/2011/03/epos-print\"><command>{escpos_hex}</command></epos-print></s:Body></s:Envelope>"
    );
    let res = client
        .post(&epos_url)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("SOAPAction", "\"\"")
        .body(soap)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let text = res.text().await.unwrap();
    assert!(text.contains("success=\"true\""));

    // 3. ePOS native XML tags
    let native_xml = r#"<?xml version="1.0" encoding="utf-8"?>
    <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
      <epos-print xmlns="http://www.epson-pos.com/schemas/2011/03/epos-print">
        <text align="center" dw="true" dh="true" em="true">NATIVE XML&#10;</text>
        <feed line="1"/>
        <symbol type="qrcode_model_2" width="4">https://thermosim.dev</symbol>
        <pulse drawer="drawer_1" time="pulse_100"/>
        <cut type="feed"/>
      </epos-print>
    </s:Body></s:Envelope>"#;
    let res = client.post(&epos_url).body(native_xml).send().await.unwrap();
    assert!(res.text().await.unwrap().contains("success=\"true\""));

    // 4. Fault injection: Cover Open -> EPTR_COVER_OPEN
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "cover_open": true }))
        .send()
        .await
        .unwrap();
    let res = client.post(&epos_url).body(native_xml).send().await.unwrap();
    let text = res.text().await.unwrap();
    assert!(text.contains("success=\"false\""));
    assert!(text.contains("code=\"EPTR_COVER_OPEN\""));

    // 5. Paper Empty -> EPTR_REC_EMPTY
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "cover_open": false, "paper_empty": true }))
        .send()
        .await
        .unwrap();
    let res = client.post(&epos_url).body(native_xml).send().await.unwrap();
    let text = res.text().await.unwrap();
    assert!(text.contains("code=\"EPTR_REC_EMPTY\""));

    // 6. Star WebPRNT OK
    client
        .put(format!("http://127.0.0.1:{}/api/state", srv.http_port))
        .json(&serde_json::json!({ "paper_empty": false }))
        .send()
        .await
        .unwrap();
    let star_xml = r#"<StarWebPrintRequest><root><alignment position="center"/><text emphasis="true">STAR WEBPRNT&#10;</text><cutpaper type="partial"/></root></StarWebPrintRequest>"#;
    let res = client.post(&star_url).body(star_xml).send().await.unwrap();
    let text = res.text().await.unwrap();
    assert!(text.contains("<success>true</success>"));
    assert!(text.contains("<code>0</code>"));
}

#[tokio::test]
async fn rest_api_sse_save_dir_and_loopback_test_print() {
    let srv = spawn_test_server(true).await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", srv.http_port);

    // Web UI loads
    let html = client.get(format!("{base}/")).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("ThermoSim"));

    // Subscribe to SSE before triggering loopback test print
    let mut sse_resp = client.get(format!("{base}/api/events")).send().await.unwrap();
    assert_eq!(sse_resp.status(), 200);

    // Trigger real loopback test print via POST /api/test-print
    let tp = client
        .post(format!("{base}/api/test-print"))
        .json(&serde_json::json!({ "kind": "escpos" }))
        .send()
        .await
        .unwrap();
    assert_eq!(tp.status(), 200);

    // Read SSE chunks until we see `job_added`
    let mut sse_buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !sse_buf.contains("job_added") {
        if let Ok(Ok(Some(chunk))) =
            tokio::time::timeout(Duration::from_millis(500), sse_resp.chunk()).await
        {
            sse_buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    assert!(sse_buf.contains("job_added"), "SSE should stream job_added event, got: {sse_buf}");

    // Verify REST job list, detail, PNG, raw, and disk save-dir
    let jobs: Vec<serde_json::Value> = client
        .get(format!("{base}/api/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    let id = jobs[0]["id"].as_u64().unwrap();

    let png_bytes = client
        .get(format!("{base}/api/jobs/{id}/image.png"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let (w, h, ink) = decode_png(&png_bytes);
    assert_eq!(w, 576);
    assert!(h > 200);
    assert!(ink > 2000);

    let raw_bytes = client
        .get(format!("{base}/api/jobs/{id}/raw"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(!raw_bytes.is_empty());

    // Check --save-dir wrote both .png and .bin
    let dir = srv._temp_dir.as_ref().unwrap().path();
    let files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(files.iter().any(|f| f.ends_with(".png")), "expected .png in save-dir: {files:?}");
    assert!(files.iter().any(|f| f.ends_with(".bin")), "expected .bin in save-dir: {files:?}");

    // DELETE /api/jobs clears store
    let del = client.delete(format!("{base}/api/jobs")).send().await.unwrap();
    assert_eq!(del.status(), 204);
    assert!(srv.state.list_jobs().is_empty());
}

#[tokio::test]
async fn tracks_multi_band_raster_boundaries_in_api() {
    let srv = spawn_test_server(false).await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", srv.http_port);

    // Send a 3-band GS v 0 receipt (512 + 512 + 244 = 1268 rows)
    let mut payload = vec![0x1B, b'@', 0x1B, b'a', 1];
    let x_bytes = 4u16; // 32 px wide
    for band_rows in [512u16, 512u16, 244u16] {
        payload.extend_from_slice(&[
            0x1D,
            b'v',
            b'0',
            0,
            (x_bytes & 0xFF) as u8,
            (x_bytes >> 8) as u8,
            (band_rows & 0xFF) as u8,
            (band_rows >> 8) as u8,
        ]);
        payload.extend(std::iter::repeat_n(0xAAu8, (x_bytes as usize) * (band_rows as usize)));
    }
    payload.extend_from_slice(&[0x1D, b'V', b'B', 0x00]);

    let mut stream = TcpStream::connect(("127.0.0.1", srv.tcp_port)).await.unwrap();
    stream.write_all(&payload).await.unwrap();
    stream.shutdown().await.unwrap();

    let mut summary = None;
    for _ in 0..40 {
        let jobs = srv.state.list_jobs();
        if let Some(first) = jobs.into_iter().next() {
            summary = Some(first);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let summary = summary.expect("multi-band job should be recorded");
    assert_eq!(summary.band_count, 3);
    assert_eq!(summary.max_band_height, 512);

    let detail: serde_json::Value = client
        .get(format!("{base}/api/jobs/{}", summary.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bands = detail["bands"].as_array().unwrap();
    assert_eq!(bands.len(), 3);
    assert_eq!(bands[0]["height"], 512);
    assert_eq!(bands[1]["height"], 512);
    assert_eq!(bands[2]["height"], 244);
    assert_eq!(bands[1]["y"].as_u64().unwrap(), bands[0]["y"].as_u64().unwrap() + 512);
    assert_eq!(bands[2]["y"].as_u64().unwrap(), bands[1]["y"].as_u64().unwrap() + 512);
    assert_eq!(bands[0]["command"], "GS v 0");
}

#[tokio::test]
async fn max_band_rows_reproduces_firmware_garbage_text_overflow() {
    let srv = spawn_test_server(false).await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", srv.http_port);

    // Enable 512-row simulated firmware raster buffer cap
    let st = client
        .put(format!("{base}/api/state"))
        .json(&serde_json::json!({ "max_band_rows": 512 }))
        .send()
        .await
        .unwrap();
    assert_eq!(st.status(), 200);
    let st_json: serde_json::Value = st.json().await.unwrap();
    assert_eq!(st_json["max_band_rows"], 512);

    // 1. Send an UN-BANDED 800-row GS v 0 command -> triggers BAND_OVERFLOW & raw garbage text
    let mut unbanded = vec![0x1B, b'@'];
    let x_bytes = 8u16;
    let rows = 800u16;
    unbanded.extend_from_slice(&[
        0x1D, b'v', b'0', 0,
        (x_bytes & 0xFF) as u8, (x_bytes >> 8) as u8,
        (rows & 0xFF) as u8, (rows >> 8) as u8,
    ]);
    // Realistic varied bitmap bytes (printable + high CP437 bytes)
    for idx in 0..((x_bytes as usize) * (rows as usize)) {
        unbanded.push(0x21 + ((idx * 37) % 180) as u8);
    }
    unbanded.extend_from_slice(&[0x1D, b'V', b'B', 0x00]);

    let mut s1 = TcpStream::connect(("127.0.0.1", srv.tcp_port)).await.unwrap();
    s1.write_all(&unbanded).await.unwrap();
    s1.shutdown().await.unwrap();

    let mut overflow_job = None;
    for _ in 0..40 {
        let jobs = srv.state.list_jobs();
        if let Some(first) = jobs.into_iter().next() {
            overflow_job = Some(first);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let overflow_job = overflow_job.expect("overflow job should be recorded");
    assert!(
        overflow_job.fault.as_deref().unwrap_or("").contains("BAND_OVERFLOW"),
        "expected BAND_OVERFLOW fault, got: {:?}",
        overflow_job.fault
    );
    assert_eq!(overflow_job.band_count, 0, "rejected raster band should not blit cleanly");
    assert!(overflow_job.ink_pixels > 500, "spilled raw bytes should render as garbage text");

    // 2. Send a properly BANDED 800-row (512 + 288) receipt -> prints cleanly with zero fault
    let mut banded = vec![0x1B, b'@'];
    for bh in [512u16, 288u16] {
        banded.extend_from_slice(&[
            0x1D, b'v', b'0', 0,
            (x_bytes & 0xFF) as u8, (x_bytes >> 8) as u8,
            (bh & 0xFF) as u8, (bh >> 8) as u8,
        ]);
        banded.extend(std::iter::repeat_n(0xAAu8, (x_bytes as usize) * (bh as usize)));
    }
    banded.extend_from_slice(&[0x1D, b'V', b'B', 0x00]);

    let mut s2 = TcpStream::connect(("127.0.0.1", srv.tcp_port)).await.unwrap();
    s2.write_all(&banded).await.unwrap();
    s2.shutdown().await.unwrap();

    let mut clean_job = None;
    for _ in 0..40 {
        let jobs = srv.state.list_jobs();
        if jobs.len() >= 2 {
            clean_job = Some(jobs[0].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let clean_job = clean_job.expect("clean banded job should be recorded");
    assert!(clean_job.fault.is_none(), "properly banded receipt must not overflow");
    assert_eq!(clean_job.band_count, 2);
    assert_eq!(clean_job.max_band_height, 512);
}
