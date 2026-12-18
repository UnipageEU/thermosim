//! Shared simulator state: printer fault toggles, job ring buffer, disk persistence,
//! and SSE live event broadcast.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    EscPosTcp,
    EpsonEpos,
    StarGraphic,
    StarLine,
    StarWebPrnt,
    CashDrawer,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::EscPosTcp => "ESC/POS TCP",
            Self::EpsonEpos => "Epson ePOS",
            Self::StarGraphic => "Star Graphic",
            Self::StarLine => "Star Line",
            Self::StarWebPrnt => "Star WebPRNT",
            Self::CashDrawer => "Cash Drawer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Receipt,
    CashDrawer,
    StatusProbe,
    FaultRejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandEntry {
    pub offset: usize,
    pub code: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RasterBand {
    pub index: usize,
    pub y: u32,
    pub height: u32,
    pub width: u32,
    pub bytes: usize,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterState {
    pub online: bool,
    pub cover_open: bool,
    pub paper_empty: bool,
    pub paper_near_end: bool,
    pub latency_ms: u64,
    pub paper_width: usize,
    /// Optional simulated firmware raster-band row cap (0 = unlimited).
    /// When > 0, any `GS v 0` / `GS 8 L` band taller than this overflows and
    /// prints raw raster bytes as text garbage, mirroring real thermal firmware.
    pub max_band_rows: u32,
}

impl PrinterState {
    pub fn new(paper_width: usize) -> Self {
        Self {
            online: true,
            cover_open: false,
            paper_empty: false,
            paper_near_end: false,
            latency_ms: 0,
            paper_width,
            max_band_rows: 0,
        }
    }

    /// Return the primary blocking Epson ePOS error code, if any.
    pub fn epos_error_code(&self) -> Option<&'static str> {
        if !self.online {
            Some("EPTR_OFFLINE")
        } else if self.cover_open {
            Some("EPTR_COVER_OPEN")
        } else if self.paper_empty {
            Some("EPTR_REC_EMPTY")
        } else {
            None
        }
    }

    /// Compute the Epson ePOS ASB status bitmask (32-bit integer as used by Epson ePOS-Print).
    /// Bit mapping per Epson ePOS-Print XML specification:
    /// - 0x00000001: NO_RESPONSE
    /// - 0x00000002: PRINT_SUCCESS
    /// - 0x00000004: DRAWER_KICK
    /// - 0x00000008: OFFLINE
    /// - 0x00000020: COVER_OPEN
    /// - 0x00020000: RECEIPT_NEAR_END
    /// - 0x00080000: RECEIPT_END
    pub fn epos_status_bits(&self) -> u32 {
        let mut bits: u32 = 0x0000_0002; // ASB online/ready baseline
        if !self.online {
            bits |= 0x0000_0008;
        }
        if self.cover_open {
            bits |= 0x0000_0020 | 0x0000_0008;
        }
        if self.paper_near_end {
            bits |= 0x0002_0000;
        }
        if self.paper_empty {
            bits |= 0x0008_0000 | 0x0000_0008;
        }
        bits
    }

    /// Compute Star ASB 9-byte status frame:
    /// `[0x23, 0x86, status_byte, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]`
    /// - `0x00` = Ready / OK
    /// - `0x28` (40) = Cover / Lid Open
    /// - `0x08` (8) = Paper Empty
    /// - `0x04` (4) = Paper Near End
    /// - `0x08` / `0x20` = Offline
    pub fn star_asb_frame(&self) -> [u8; 9] {
        let status_byte = if self.cover_open {
            0x28
        } else if self.paper_empty {
            0x08
        } else if !self.online {
            0x20
        } else if self.paper_near_end {
            0x04
        } else {
            0x00
        };
        [0x23, 0x86, status_byte, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
    }

    /// Compute ESC/POS `GS r n` status byte.
    /// `n = 1` or `'1'` (0x31): Paper sensor status:
    /// - bits 0,1 = paper near-end (0x03)
    /// - bits 2,3 = paper empty (0x0C)
    /// `n = 2` or `'2'` (0x32): Drawer kick-out connector status (0x00)
    pub fn escpos_gs_r_byte(&self, n: u8) -> u8 {
        match n {
            1 | b'1' => {
                let mut b = 0x00u8;
                if self.paper_near_end {
                    b |= 0x03;
                }
                if self.paper_empty {
                    b |= 0x0C;
                }
                b
            }
            2 | b'2' => 0x00,
            _ => 0x00,
        }
    }

    /// Compute ESC/POS `DLE EOT n` real-time status byte.
    pub fn escpos_dle_eot_byte(&self, n: u8) -> u8 {
        match n {
            1 => {
                // Printer status: bit 3 = offline
                let mut b = 0x16u8;
                if !self.online || self.cover_open || self.paper_empty {
                    b |= 0x08;
                }
                b
            }
            2 => {
                // Offline cause: bit 2 = cover open, bit 5 = paper end, bit 6 = error
                let mut b = 0x12u8;
                if self.cover_open {
                    b |= 0x04;
                }
                if self.paper_empty {
                    b |= 0x20;
                }
                if !self.online {
                    b |= 0x40;
                }
                b
            }
            3 => {
                // Error cause
                0x12u8
            }
            4 => {
                // Paper roll sensor: bits 2,3 = near end (0x0C), bits 5,6 = empty (0x60)
                let mut b = 0x12u8;
                if self.paper_near_end {
                    b |= 0x0C;
                }
                if self.paper_empty {
                    b |= 0x60;
                }
                b
            }
            _ => 0x12u8,
        }
    }

    pub fn status_summary(&self) -> &'static str {
        if !self.online {
            "Offline"
        } else if self.cover_open {
            "Cover Open"
        } else if self.paper_empty {
            "Paper Empty"
        } else if self.paper_near_end {
            "Paper Near End"
        } else {
            "Online / Ready"
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrinterStatePatch {
    pub online: Option<bool>,
    pub cover_open: Option<bool>,
    pub paper_empty: Option<bool>,
    pub paper_near_end: Option<bool>,
    pub latency_ms: Option<u64>,
    pub paper_width: Option<usize>,
    pub max_band_rows: Option<u32>,
}

/// Full stored job (including raw bytes and rendered PNG).
#[derive(Debug, Clone)]
pub struct StoredJob {
    pub id: u64,
    pub timestamp: DateTime<Utc>,
    pub protocol: Protocol,
    pub transport: String,
    pub kind: JobKind,
    pub summary: String,
    pub bytes_len: usize,
    pub width: u32,
    pub height: u32,
    pub ink_pixels: usize,
    pub cut_count: usize,
    pub drawer_kicks: usize,
    pub fault: Option<String>,
    pub commands: Vec<CommandEntry>,
    pub bands: Vec<RasterBand>,
    pub raw: Vec<u8>,
    pub png: Vec<u8>,
}

/// Compact summary returned in `GET /api/jobs` and SSE `job` events.
#[derive(Debug, Clone, Serialize)]
pub struct JobSummary {
    pub id: u64,
    pub timestamp: DateTime<Utc>,
    pub protocol: Protocol,
    pub protocol_label: &'static str,
    pub transport: String,
    pub kind: JobKind,
    pub summary: String,
    pub bytes_len: usize,
    pub width: u32,
    pub height: u32,
    pub ink_pixels: usize,
    pub cut_count: usize,
    pub drawer_kicks: usize,
    pub fault: Option<String>,
    pub has_image: bool,
    pub command_count: usize,
    pub band_count: usize,
    pub max_band_height: u32,
}

/// Detailed job payload returned by `GET /api/jobs/:id`.
#[derive(Debug, Clone, Serialize)]
pub struct JobDetail {
    #[serde(flatten)]
    pub meta: JobSummary,
    pub commands: Vec<CommandEntry>,
    pub bands: Vec<RasterBand>,
    pub raw_hex: String,
}

impl StoredJob {
    pub fn to_summary(&self) -> JobSummary {
        let max_band_height = self.bands.iter().map(|b| b.height).max().unwrap_or(0);
        JobSummary {
            id: self.id,
            timestamp: self.timestamp,
            protocol: self.protocol,
            protocol_label: self.protocol.label(),
            transport: self.transport.clone(),
            kind: self.kind,
            summary: self.summary.clone(),
            bytes_len: self.bytes_len,
            width: self.width,
            height: self.height,
            ink_pixels: self.ink_pixels,
            cut_count: self.cut_count,
            drawer_kicks: self.drawer_kicks,
            fault: self.fault.clone(),
            has_image: !self.png.is_empty(),
            command_count: self.commands.len(),
            band_count: self.bands.len(),
            max_band_height,
        }
    }

    pub fn to_detail(&self) -> JobDetail {
        // Limit raw hex inline representation to 64 KiB (UI can still download full raw via /raw)
        let preview_slice = if self.raw.len() > 65_536 {
            &self.raw[..65_536]
        } else {
            &self.raw
        };
        JobDetail {
            meta: self.to_summary(),
            commands: self.commands.clone(),
            bands: self.bands.clone(),
            raw_hex: hex::encode(preview_slice),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SseEvent {
    JobAdded { job: JobSummary },
    JobsCleared,
    StateChanged { state: PrinterState },
}

pub struct ServerEndpoints {
    pub bind: String,
    pub tcp_port: u16,
    pub star_port: Option<u16>,
    pub http_port: u16,
}

pub struct AppState {
    next_id: AtomicU64,
    max_jobs: usize,
    save_dir: Option<PathBuf>,
    pub endpoints: ServerEndpoints,
    printer: RwLock<PrinterState>,
    jobs: RwLock<VecDeque<StoredJob>>,
    events: broadcast::Sender<SseEvent>,
}

impl AppState {
    pub fn new(
        paper_width: usize,
        max_jobs: usize,
        save_dir: Option<PathBuf>,
        endpoints: ServerEndpoints,
    ) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            next_id: AtomicU64::new(1),
            max_jobs: max_jobs.max(1),
            save_dir,
            endpoints,
            printer: RwLock::new(PrinterState::new(paper_width)),
            jobs: RwLock::new(VecDeque::with_capacity(max_jobs.min(1024))),
            events: tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SseEvent> {
        self.events.subscribe()
    }

    pub fn printer_state(&self) -> PrinterState {
        self.printer.read().unwrap().clone()
    }

    pub fn update_printer_state(&self, patch: PrinterStatePatch) -> PrinterState {
        let updated = {
            let mut st = self.printer.write().unwrap();
            if let Some(v) = patch.online {
                st.online = v;
            }
            if let Some(v) = patch.cover_open {
                st.cover_open = v;
            }
            if let Some(v) = patch.paper_empty {
                st.paper_empty = v;
            }
            if let Some(v) = patch.paper_near_end {
                st.paper_near_end = v;
            }
            if let Some(v) = patch.latency_ms {
                st.latency_ms = v.min(30_000);
            }
            if let Some(v) = patch.paper_width {
                st.paper_width = v.clamp(128, 1280);
            }
            if let Some(v) = patch.max_band_rows {
                st.max_band_rows = v.min(16_384);
            }
            st.clone()
        };
        let _ = self.events.send(SseEvent::StateChanged {
            state: updated.clone(),
        });
        updated
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_job(
        &self,
        protocol: Protocol,
        transport: String,
        kind: JobKind,
        summary: String,
        raw: Vec<u8>,
        png: Vec<u8>,
        width: u32,
        height: u32,
        ink_pixels: usize,
        cut_count: usize,
        drawer_kicks: usize,
        fault: Option<String>,
        commands: Vec<CommandEntry>,
        bands: Vec<RasterBand>,
    ) -> JobSummary {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let timestamp = Utc::now();
        let bytes_len = raw.len();

        let job = StoredJob {
            id,
            timestamp,
            protocol,
            transport,
            kind,
            summary,
            bytes_len,
            width,
            height,
            ink_pixels,
            cut_count,
            drawer_kicks,
            fault,
            commands,
            bands,
            raw,
            png,
        };

        if let Some(ref dir) = self.save_dir {
            if let Err(e) = save_job_to_disk(dir, &job) {
                eprintln!("[thermosim] failed to save job #{id} to disk: {e}");
            }
        }

        let summary_dto = job.to_summary();
        {
            let mut list = self.jobs.write().unwrap();
            list.push_front(job);
            while list.len() > self.max_jobs {
                list.pop_back();
            }
        }
        let _ = self.events.send(SseEvent::JobAdded {
            job: summary_dto.clone(),
        });
        summary_dto
    }

    pub fn list_jobs(&self) -> Vec<JobSummary> {
        self.jobs
            .read()
            .unwrap()
            .iter()
            .map(StoredJob::to_summary)
            .collect()
    }

    pub fn get_job(&self, id: u64) -> Option<StoredJob> {
        self.jobs
            .read()
            .unwrap()
            .iter()
            .find(|j| j.id == id)
            .cloned()
    }

    pub fn clear_jobs(&self) {
        self.jobs.write().unwrap().clear();
        let _ = self.events.send(SseEvent::JobsCleared);
    }
}

fn save_job_to_disk(dir: &PathBuf, job: &StoredJob) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let ts = job.timestamp.format("%Y%m%d-%H%M%S");
    let stem = format!("job-{:04}-{}-{:?}", job.id, ts, job.protocol).to_lowercase();
    std::fs::write(dir.join(format!("{stem}.bin")), &job.raw)?;
    if !job.png.is_empty() {
        std::fs::write(dir.join(format!("{stem}.png")), &job.png)?;
    }
    Ok(())
}
