//! Async Tokio TCP server for ESC/POS, Star Graphic, Star Line, and StarPRNT.

use crate::protocol::{
    detect_tcp_protocol, escpos, scan_status_replies, star, DetectedTcpProtocol, RenderedJob,
};
use crate::state::{AppState, JobKind, Protocol};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// Run a bound TCP listener until the task is cancelled.
pub async fn serve_tcp(listener: TcpListener, state: Arc<AppState>, forced_star: bool) {
    let local_port = listener
        .local_addr()
        .map(|a| a.port())
        .unwrap_or(if forced_star { 9101 } else { 9100 });

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    handle_connection(stream, peer, local_port, state, forced_star).await;
                });
            }
            Err(e) => {
                eprintln!("[thermosim] TCP accept error on :{local_port}: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    local_port: u16,
    state: Arc<AppState>,
    forced_star: bool,
) {
    let _ = stream.set_nodelay(true);
    let transport = format!("TCP :{local_port} ({})", peer.ip());

    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let mut replied_status_count = 0usize;

    loop {
        // When we already have buffered bytes, wait at most 250ms for more bytes
        // so persistent TCP clients (that keep the socket open between jobs) still
        // get their job rendered & flushed cleanly!
        let read_res = if buffer.is_empty() {
            stream.read(&mut chunk).await.map(Some)
        } else {
            match timeout(Duration::from_millis(250), stream.read(&mut chunk)).await {
                Ok(res) => res.map(Some),
                Err(_) => Ok(None), // Idle timeout -> flush current job
            }
        };

        match read_res {
            Ok(Some(0)) => {
                // Clean EOF
                if !buffer.is_empty() {
                    let ps = state.printer_state();
                    let replies = scan_status_replies(&buffer, forced_star, &ps);
                    if replies.len() > replied_status_count {
                        for reply in &replies[replied_status_count..] {
                            let _ = stream.write_all(reply).await;
                        }
                        let _ = stream.flush().await;
                    }
                    commit_tcp_buffer(&buffer, &transport, &state, forced_star);
                    buffer.clear();
                }
                break;
            }
            Ok(Some(n)) => {
                buffer.extend_from_slice(&chunk[..n]);

                // Protocol-aware scan for status requests (GS r, DLE EOT, ESC ACK SOH, ESC GS ETX, ENQ).
                // Reply immediately so clients like SocketServer.js waiting on `data` complete without timeout!
                let ps = state.printer_state();
                let replies = scan_status_replies(&buffer, forced_star, &ps);
                if replies.len() > replied_status_count {
                    if ps.latency_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ps.latency_ms)).await;
                    }
                    let mut write_failed = false;
                    for reply in &replies[replied_status_count..] {
                        if stream.write_all(reply).await.is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                    let _ = stream.flush().await;
                    replied_status_count = replies.len();
                    if write_failed {
                        commit_tcp_buffer(&buffer, &transport, &state, forced_star);
                        break;
                    }
                }
            }
            Ok(None) => {
                // Idle flush for persistent TCP sockets
                if !buffer.is_empty() {
                    commit_tcp_buffer(&buffer, &transport, &state, forced_star);
                    buffer.clear();
                    replied_status_count = 0;
                }
            }
            Err(_) => {
                if !buffer.is_empty() {
                    commit_tcp_buffer(&buffer, &transport, &state, forced_star);
                }
                break;
            }
        }
    }
}

fn commit_tcp_buffer(data: &[u8], transport: &str, state: &Arc<AppState>, forced_star: bool) {
    let ps = state.printer_state();
    let jobs: Vec<RenderedJob> = if forced_star {
        star::parse_and_render(data, ps.paper_width)
    } else {
        match detect_tcp_protocol(data) {
            DetectedTcpProtocol::EscPos => escpos::parse_and_render_with_limit(
                data,
                ps.paper_width,
                Protocol::EscPosTcp,
                ps.max_band_rows,
            ),
            DetectedTcpProtocol::StarGraphic
            | DetectedTcpProtocol::StarLine
            | DetectedTcpProtocol::StarDrawerBel
            | DetectedTcpProtocol::StarStatusProbe => star::parse_and_render(data, ps.paper_width),
        }
    };

    let active_fault = ps.epos_error_code().map(|c| {
        format!("{c} ({})", ps.status_summary())
    });

    for job in jobs {
        let merged_fault = active_fault.clone().or(job.fault);
        let kind = if active_fault.is_some() && job.kind == JobKind::Receipt {
            JobKind::FaultRejected
        } else {
            job.kind
        };
        let summary = if let Some(ref f) = merged_fault {
            format!("{} [{}]", job.summary, f)
        } else {
            job.summary
        };
        state.push_job(
            job.protocol,
            transport.to_string(),
            kind,
            summary,
            job.raw,
            job.png,
            job.width,
            job.height,
            job.ink_pixels,
            job.cut_count,
            job.drawer_kicks,
            merged_fault,
            job.commands,
            job.bands,
        );
    }
}
