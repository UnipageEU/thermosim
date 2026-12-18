# ThermoSim

A single-binary, zero-dependency thermal printer simulator with an embedded live Web UI.

Test POS printing without physical hardware. ThermoSim speaks wire-level **ESC/POS TCP**, **Epson ePOS-Print HTTP/XML**, **StarPRNT / Star Graphic / Star Line TCP**, and **Star WebPRNT**, renders receipts to monochrome thermal PNGs using a built-in bitmap font, and streams jobs live to a desktop & mobile Web UI.

![ThermoSim Web UI](docs/screenshot.png)

## Protocols

| Protocol | Transport | Default Endpoint | Highlights |
| :--- | :--- | :--- | :--- |
| **ESC/POS** | Raw TCP | `:9100` | Text styles, CP437/CP858/CP1252, `GS v 0`, `GS 8 L` / `GS ( L`, `ESC *`, `GS ( k` QR, `GS V` cut splitting, `ESC p` drawer, `GS r` / `DLE EOT` status |
| **Epson ePOS-Print** | HTTP/XML | `POST /cgi-bin/epos/service.cgi` | Full CORS, `<command>` raw hex, native XML tags, Epson error codes & 32-bit ASB bitmask |
| **Star Graphic / Line** | Raw TCP | `:9100` (auto) or `--star-port` | `ESC * r A/B`, `'b'` raster rows, Star Line styling & QR, `BEL` drawer, 9-byte Star ASB status replies |
| **Star WebPRNT** | HTTP/XML | `POST /StarWebPRNT/SendMessage` | Full CORS, `<text>`, `<bitimage>`, `<qrcode>`, `<cutpaper>`, `<peripheral>`, `<raw>` |

## Install

Download a prebuilt binary from [GitHub Releases](https://github.com/UnipageEU/thermosim/releases/latest) (macOS Apple Silicon/Intel, Windows x64/ARM64, Linux x64 static musl/ARM64), or build from source with Rust 1.75+:

```bash
git clone https://github.com/UnipageEU/thermosim.git
cd thermosim
cargo install --path .
thermosim --open
```

## Usage

```bash
# Local development (opens Web UI at http://127.0.0.1:8008)
thermosim --open

# Bind on LAN so tablets, phones, and POS terminals can print to your machine
thermosim --bind 0.0.0.0 --tcp-port 9100 --star-port 9101 --http-port 8008
```

Key flags: `--bind`, `--tcp-port` (`9100`), `--star-port` (optional), `--http-port` (`8008`), `--width` (`576` = 80mm, `384` = 58mm), `--max-jobs` (`100`), `--save-dir <PATH>`, `--open`.

### Quick Test

```bash
# Raw ESC/POS over TCP
printf '\x1b@\x1ba\x01\x1d!\x11HELLO POS\n\x1d!\x00Total: $12.50\n\n\x1dVB\x00' | nc 127.0.0.1 9100
```

## REST & Fault-Injection API

Drive ThermoSim from Playwright, Cypress, or CI suites:

- `GET /api/jobs` · `GET /api/jobs/:id` · `GET /api/jobs/:id/image.png` · `GET /api/jobs/:id/raw` · `DELETE /api/jobs`
- `GET /api/state` · `PUT /api/state` — toggle `online`, `cover_open`, `paper_empty`, `paper_near_end`, `latency_ms`, `paper_width`
- `GET /api/events` — Server-Sent Events stream (`job_added`, `jobs_cleared`, `state_changed`)
- `POST /api/test-print` — trigger a loopback test job (`escpos`, `epos`, `star_graphic`, `star_line`, `star_webprnt`, `drawer`)

```bash
# Inject a cover-open fault (ePOS -> EPTR_COVER_OPEN, Star ASB -> 0x28, ESC/POS DLE EOT 2 -> bit 2)
curl -s -X PUT http://127.0.0.1:8008/api/state -H 'Content-Type: application/json' -d '{"cover_open":true}'
```

## About Unipage

Built and open-sourced by [Unipage](https://unipage.be) — powering ordering, POS, and kitchen workflows for hospitality businesses. Explore our developer platform and integrations at [developer.unipage.be](https://developer.unipage.be).

## License

MIT — see [LICENSE](LICENSE).
