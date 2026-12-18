//! Wire-level thermal printer protocol engines:
//! - ESC/POS (TCP + embedded inside ePOS `<command>`)
//! - StarPRNT / Star Graphic Raster / Star Line (TCP)
//! - Epson ePOS-Print HTTP/XML (`/cgi-bin/epos/service.cgi`)
//! - Star WebPRNT HTTP/XML (`/StarWebPRNT/SendMessage`)

pub mod epos_xml;
pub mod escpos;
pub mod star;
pub mod star_webprnt;

use crate::state::{CommandEntry, JobKind, PrinterState, Protocol, RasterBand};

/// One rendered receipt/event extracted from an incoming print payload.
#[derive(Debug, Clone)]
pub struct RenderedJob {
    pub protocol: Protocol,
    pub kind: JobKind,
    pub summary: String,
    pub raw: Vec<u8>,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub ink_pixels: usize,
    pub cut_count: usize,
    pub drawer_kicks: usize,
    pub fault: Option<String>,
    pub commands: Vec<CommandEntry>,
    pub bands: Vec<RasterBand>,
}

/// Detected TCP wire protocol on the shared `--tcp-port`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedTcpProtocol {
    EscPos,
    StarGraphic,
    StarLine,
    StarDrawerBel,
    StarStatusProbe,
}

/// Auto-detect whether a TCP byte stream is ESC/POS, Star Graphic Raster, Star Line,
/// standalone Star `BEL` cash drawer, or Star status probe.
pub fn detect_tcp_protocol(data: &[u8]) -> DetectedTcpProtocol {
    if data.is_empty() {
        return DetectedTcpProtocol::EscPos;
    }

    // Standalone BEL (0x07) or sequence of BELs = Star cash drawer kick
    if data.iter().all(|&b| b == 0x07) {
        return DetectedTcpProtocol::StarDrawerBel;
    }

    // Standalone Star status probes
    if data == b"\x1b\x06\x01"
        || data == b"\x05"
        || (data.starts_with(b"\x1b\x1d\x03") && data.len() <= 8)
    {
        return DetectedTcpProtocol::StarStatusProbe;
    }

    // Scan first 512 bytes for unambiguous protocol signatures
    let probe = &data[..data.len().min(512)];

    // Star Graphic Raster signatures: `ESC * r A` or `ESC RS a` + `ESC * r`
    if contains_subslice(probe, b"\x1b*rA") || contains_subslice(probe, b"\x1b*rR") {
        return DetectedTcpProtocol::StarGraphic;
    }

    // Star Line / StarPRNT signatures:
    // - `ESC GS` (0x1B 0x1D) is unique to Star (ESC/POS uses bare GS = 0x1D)
    // - `ESC RS` (0x1B 0x1E) is unique to Star
    // - `ESC ACK SOH` (0x1B 0x06 0x01) is Star ASB enquiry
    if contains_subslice(probe, b"\x1b\x1d")
        || contains_subslice(probe, b"\x1b\x1e")
        || contains_subslice(probe, b"\x1b\x06\x01")
    {
        if contains_subslice(data, b"\x1b*rA") {
            return DetectedTcpProtocol::StarGraphic;
        }
        return DetectedTcpProtocol::StarLine;
    }

    // Also check tail for Star close/ASB markers if header was plain text
    let tail_start = data.len().saturating_sub(32);
    let tail = &data[tail_start..];
    if contains_subslice(tail, b"\x1b\x06\x01") || contains_subslice(tail, b"\x1b\x1d\x03") {
        return DetectedTcpProtocol::StarLine;
    }

    DetectedTcpProtocol::EscPos
}

/// Scan a TCP buffer with protocol-awareness (skipping binary raster payloads!) and return
/// all status reply frames that should be sent back over the TCP socket.
pub fn scan_status_replies(
    data: &[u8],
    forced_star: bool,
    state: &PrinterState,
) -> Vec<Vec<u8>> {
    let detected = if forced_star {
        if contains_subslice(&data[..data.len().min(512)], b"\x1b*rA") {
            DetectedTcpProtocol::StarGraphic
        } else if data.iter().all(|&b| b == 0x07) {
            DetectedTcpProtocol::StarDrawerBel
        } else {
            DetectedTcpProtocol::StarLine
        }
    } else {
        detect_tcp_protocol(data)
    };

    match detected {
        DetectedTcpProtocol::EscPos => escpos::scan_status_replies(data, state),
        DetectedTcpProtocol::StarGraphic
        | DetectedTcpProtocol::StarLine
        | DetectedTcpProtocol::StarStatusProbe => star::scan_status_replies(data, state),
        DetectedTcpProtocol::StarDrawerBel => Vec::new(),
    }
}

pub(crate) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}
