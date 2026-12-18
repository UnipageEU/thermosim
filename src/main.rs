//! ThermoSim CLI entry point.

use clap::Parser;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use thermosim::server::{http, tcp};
use thermosim::state::{AppState, ServerEndpoints};
use tokio::net::TcpListener;

/// Zero-dependency cross-platform thermal printer simulator with an embedded live Web UI.
///
/// Simulates ESC/POS TCP, Epson ePOS-Print HTTP XML, StarPRNT / Star Graphic / Star Line TCP,
/// and Star WebPRNT HTTP — rendering every incoming receipt live to PNG.
#[derive(Parser, Debug)]
#[command(name = "thermosim", version, about)]
struct Cli {
    /// IP address to bind listeners to (use 0.0.0.0 for LAN / mobile POS devices)
    #[arg(long, default_value = "127.0.0.1")]
    bind: IpAddr,

    /// TCP port for raw ESC/POS + Star Graphic + Star Line auto-detection
    #[arg(long, default_value_t = 9100)]
    tcp_port: u16,

    /// Optional dedicated second TCP port forced to StarPRNT / Star Graphic / Star Line
    #[arg(long)]
    star_port: Option<u16>,

    /// HTTP port serving the embedded Web UI, Epson ePOS-Print, Star WebPRNT, and REST/SSE API
    #[arg(long, default_value_t = 8008)]
    http_port: u16,

    /// Paper roll width in dots (576 = 80mm / 48 CPL, 384 = 58mm / 32 CPL)
    #[arg(long, default_value_t = 576)]
    width: usize,

    /// Optional simulated firmware max raster band rows (0 = unlimited; e.g. 512, 2048, 4096)
    #[arg(long, default_value_t = 0)]
    max_band_rows: u32,

    /// Maximum number of recent print jobs retained in the in-memory ring buffer
    #[arg(long, default_value_t = 100)]
    max_jobs: usize,

    /// Optional directory to also save every received receipt (.png) and wire payload (.bin)
    #[arg(long)]
    save_dir: Option<PathBuf>,

    /// Open the embedded live Web UI in your default browser on startup
    #[arg(long)]
    open: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let tcp_addr = SocketAddr::new(cli.bind, cli.tcp_port);
    let http_addr = SocketAddr::new(cli.bind, cli.http_port);

    let tcp_listener = TcpListener::bind(tcp_addr)
        .await
        .map_err(|e| format!("Failed to bind TCP listener on {tcp_addr}: {e}"))?;
    let actual_tcp_port = tcp_listener.local_addr()?.port();

    let star_listener = if let Some(sp) = cli.star_port {
        let star_addr = SocketAddr::new(cli.bind, sp);
        Some(
            TcpListener::bind(star_addr)
                .await
                .map_err(|e| format!("Failed to bind Star TCP listener on {star_addr}: {e}"))?,
        )
    } else {
        None
    };
    let actual_star_port = star_listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());

    let http_listener = TcpListener::bind(http_addr)
        .await
        .map_err(|e| format!("Failed to bind HTTP listener on {http_addr}: {e}"))?;
    let actual_http_port = http_listener.local_addr()?.port();

    let state = Arc::new(AppState::new(
        cli.width,
        cli.max_jobs,
        cli.save_dir.clone(),
        ServerEndpoints {
            bind: cli.bind.to_string(),
            tcp_port: actual_tcp_port,
            star_port: actual_star_port,
            http_port: actual_http_port,
        },
    ));
    if cli.max_band_rows > 0 {
        state.update_printer_state(thermosim::state::PrinterStatePatch {
            online: None,
            cover_open: None,
            paper_empty: None,
            paper_near_end: None,
            latency_ms: None,
            paper_width: None,
            max_band_rows: Some(cli.max_band_rows),
        });
    }

    print_banner(
        cli.bind,
        actual_tcp_port,
        actual_star_port,
        actual_http_port,
        cli.width,
        cli.max_jobs,
        cli.save_dir.as_ref(),
    );

    if cli.open {
        let display_host = if cli.bind.is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            cli.bind.to_string()
        };
        let url = format!("http://{display_host}:{actual_http_port}/");
        let _ = open::that(url);
    }

    // Spawn TCP listener(s)
    let tcp_state = Arc::clone(&state);
    let tcp_handle = tokio::spawn(async move {
        tcp::serve_tcp(tcp_listener, tcp_state, false).await;
    });

    let star_handle = star_listener.map(|listener| {
        let s = Arc::clone(&state);
        tokio::spawn(async move {
            tcp::serve_tcp(listener, s, true).await;
        })
    });

    // Serve HTTP / Web UI with graceful Ctrl-C shutdown
    let app = http::build_router(state);
    axum::serve(http_listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tcp_handle.abort();
    if let Some(h) = star_handle {
        h.abort();
    }
    println!("\n[thermosim] Stopped cleanly.");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn print_banner(
    bind: IpAddr,
    tcp_port: u16,
    star_port: Option<u16>,
    http_port: u16,
    width: usize,
    max_jobs: usize,
    save_dir: Option<&PathBuf>,
) {
    let host = if bind.is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        bind.to_string()
    };
    let paper_mm = if width <= 400 { "58mm" } else { "80mm" };

    println!("┌──────────────────────────────────────────────────────────────────┐");
    println!(
        "│  ThermoSim v{:<52} │",
        env!("CARGO_PKG_VERSION")
    );
    println!("│  Thermal Printer Simulator (ESC/POS · ePOS · StarPRNT · WebPRNT) │");
    println!("└──────────────────────────────────────────────────────────────────┘");
    println!();
    println!("  Web UI:            http://{host}:{http_port}/");
    println!("  TCP (Auto):        {bind}:{tcp_port}  (ESC/POS + Star Graphic + Star Line)");
    if let Some(sp) = star_port {
        println!("  TCP (StarPRNT):    {bind}:{sp}  (Dedicated StarPRNT / Star Graphic)");
    }
    println!("  Epson ePOS-Print:  http://{host}:{http_port}/cgi-bin/epos/service.cgi");
    println!("  Star WebPRNT:      http://{host}:{http_port}/StarWebPRNT/SendMessage");
    println!("  REST / SSE API:    http://{host}:{http_port}/api/jobs  |  /api/state  |  /api/events");
    println!(
        "  Paper Config:      {width} dots ({paper_mm})  |  Ring buffer: {max_jobs} jobs"
    );
    if let Some(dir) = save_dir {
        println!("  Save Directory:    {}", dir.display());
    }
    println!();
    println!("  Quick test commands:");
    println!(
        "    ESC/POS TCP:  printf '\\x1b@\\x1ba\\x01Hello ThermoSim!\\n\\n\\x1dVB\\x00' | nc {host} {tcp_port}"
    );
    println!(
        "    Test print:   curl -s -X POST http://{host}:{http_port}/api/test-print -H 'Content-Type: application/json' -d '{{\"kind\":\"escpos\"}}'"
    );
    println!(
        "    Fault toggle: curl -s -X PUT http://{host}:{http_port}/api/state -H 'Content-Type: application/json' -d '{{\"cover_open\":true}}'"
    );
    println!();
    println!("  Press Ctrl+C to stop.");
}
