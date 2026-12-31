# Breve

Native macOS screen recorder that turns a screen or region into an optimized GIF in real time.

- **Rust only, no Electron, no Swift, no ffmpeg, no gifski.** One ~820 KB binary linked only against system frameworks.
- **Apple Silicon native** (arm64), with a hardware-accelerated ScreenCaptureKit capture path.
- **Streams straight to GIF.** Frames are quantized, delta-encoded, and LZW-compressed while you record; stopping is instant.
- **Multi-display region picker** with pixel-accurate Retina output.

Kap is an Electron app that records to a video file and converts it to GIF after you stop. Breve captures frames from ScreenCaptureKit and feeds an in-process GIF encoder directly: no intermediate video, no second conversion pass, no external tools.

## Performance

Measured on an Apple M1, macOS 26.5, release build:

| Workload (800×450, 30 fps) | Encoder time | Throughput | Output |
|---|---:|---:|---:|
| Screen-like UI (moving window, scrolling text, cursor) | **1.24 ms/frame** | **~800 fps** (26× the 30 fps capture budget) | 0.66 MB for 10 s |
| Every pixel changing every frame (procedural video) | 8.0 ms/frame | ~125 fps (4× the capture budget) | 11.9 MB for 3 s |

Finalizing a recording takes microseconds: the GIF trailer is written and the file is renamed into place. Frame capture and display scaling run on ScreenCaptureKit's GPU path; the encoder keeps up with 30 fps capture using a fraction of one CPU core.

Reproduce with:

```bash
cargo run --release --example bench          # screen-like content
cargo run --release --example bench -- video # worst-case full-frame changes
```

## Install

Requirements: macOS 13 or newer (Apple Silicon recommended), Rust 1.85+, and the Xcode Command Line Tools linker (`xcode-select --install`). No Swift toolchain is needed.

```bash
git clone https://github.com/matthewghuang/breve && cd breve
cargo build --release
./target/release/breve --help
```

Build the app bundle and launch it from Finder/Spotlight:

```bash
./scripts/bundle.sh
open dist/Breve.app
```

Or install the CLI on your `PATH`:

```bash
cargo install --path .
```

## Usage

### Interactive (default)

Run `breve` with no arguments (or open `Breve.app`):

1. Every display dims and shows a selection overlay.
   - **Drag** to select a region. The badge shows the exact output pixel size.
   - **Click** without dragging to capture the whole display.
   - **Esc** cancels.
2. Recording starts immediately. A small HUD appears in the top-right corner with the elapsed time.
   - **Click the HUD** to stop. **Esc** also stops while Breve is the active app; **Ctrl-C** stops from a terminal.
   - Focus returns to the app you were recording; Breve's own windows are excluded from the capture.
3. The GIF is written to `~/Desktop/Breve YYYY-MM-DD at HH.MM.SS.gif`. When launched from Finder, the finished file is revealed in Finder. From a terminal, the path and timing stats are printed.

### Scripted recording

```bash
# Region in points relative to the selected display (top-left origin)
breve --region 0,0,800,600 --duration 5 -o demo.gif

# Full main display at 20 fps, capped to 640 px wide
breve --display 1 --fps 20 --max-width 640 -o screen.gif

# List displays (ID, point bounds, pixel size, scale)
breve displays

# End-to-end verification: captures an animated demo window through
# ScreenCaptureKit (own-process API, no permission prompt) and validates the GIF
breve selftest
```

`Ctrl-C` stops a recording early; the GIF up to that point is still finalized.

### Options

| Option | Default | Description |
|---|---|---|
| `-r, --region X,Y,W,H` | none | Capture a region in points (top-left origin, relative to the chosen display). Requires permission. |
| `-d, --display ID` | main display | Display ID from `breve displays`. Without `--region`, records the full display. |
| `-o, --output PATH` | timestamped file on Desktop | Output GIF path (a directory picks a timestamped name; no extension adds `.gif`). |
| `--fps N` | `30` | Capture frame rate, 1–50 (GIF delays are multiples of 10 ms). |
| `--max-width PX` | `800` | Downscale output so width ≤ PX; `0` keeps native pixels. Aspect ratio is preserved. |
| `--no-cursor` | off | Hide the mouse cursor. |
| `--highlight-clicks` | off | Show click highlights (macOS 15+). |
| `--no-dither` | off | Disable ordered dithering (smaller files, more banding). |
| `--duration SECONDS` | none | Stop automatically after this long. |

### Screen Recording permission

macOS requires permission for the process that launches `breve`:

- **Terminal/CLI:** System Settings → Privacy & Security → Screen Recording → enable your terminal app, then restart it.
- **App bundle:** launch `dist/Breve.app` once and accept the prompt (or enable *Breve* in the same pane), then launch it again.

After granting access, the responsible app must be restarted. `breve selftest` and `breve displays` do not require Screen Recording permission.

## How it works

```text
SCStream (ScreenCaptureKit)
  GPU: capture display/region/window, scale to target pixels, 32BGRA frames
        │
        ▼  sample queue: copy + convert to RGB8 (respects row stride)
  bounded channel (4 frames) — backpressure, no dropped frames
        │
        ▼  encoder thread (runs concurrently with capture)
  compare with previous frame → changed mask + bounding box + 5-5-5 histogram
  adaptive median-cut palette (≤255 colors + reserved transparent index 255)
  32K-entry lookup table; gated 8×8 Bayer dither only where error is visible
  crop delta to bounding box; unchanged pixels stay transparent (disposal=Keep)
  LZW pre-encode immediately, buffer frame until its display duration is known
        │
        ▼
  BufWriter → hidden .partial file → atomic rename when stopped
```

Details that matter:

- **Adaptive palettes.** A frame reuses the current palette while its mean squared error stays ≤ 100; a new median-cut palette is built only when new content needs it. Flat colors are reproduced exactly by tracking real per-bin RGB sums, not just 5-bit bin centers.
- **Delta frames.** Only changed pixels are encoded. Unchanged pixels use the transparent index and frames are cropped to the changed bounding box, shrinking files dramatically for screen content. The first frame covers the whole canvas.
- **Accurate timing.** Frame delays come from ScreenCaptureKit presentation timestamps, quantized to centiseconds with accumulated rounding. Consecutive identical frames are merged into one longer delay; the last frame gets one nominal frame duration.
- **Real-time compression.** Each frame is LZW-compressed as soon as it arrives, so stopping only writes the pending frame and the GIF trailer.
- **Retina and multi-display.** ScreenCaptureKit scales directly to the requested output size; the selection overlay covers every display and reports pixel dimensions at each display's backing scale.

## Quality and limitations

- GIF: 256 colors per frame (255 + transparency), up to 50 fps, ordered dithering on by default.
- Interactive region selection is limited to one display at a time; click to capture a full display.
- No audio, webcam, or window-picker UI. Window capture exists in the capture layer and is exercised by `breve selftest`.
- ScreenCaptureKit's public API begins at macOS 12.3; Breve targets macOS 13+. `breve selftest` requires macOS 14.4+ for the own-process capture API.

## Development

```bash
cargo test                          # geometry, quantizer, GIF round-trip, recording helpers
cargo run --release --example bench # throughput benchmark
cargo run --release -- selftest     # live ScreenCaptureKit → GIF verification
```

Layout:

| Path | Contents |
|---|---|
| `src/capture.rs` | ScreenCaptureKit stream, frame conversion, permission/error handling |
| `src/encode/` | Streaming GIF recorder (`mod.rs`) and adaptive median-cut quantizer (`quantize.rs`) |
| `src/geometry.rs` | Cocoa/Quartz/display-local coordinate conversions and sizing math |
| `src/recording.rs` | Session lifecycle, output paths, capture → encoder channel |
| `src/ui.rs` | AppKit selection overlay, HUD, manual event pump |
| `src/selftest.rs` | Animated demo window captured through ScreenCaptureKit |
| `tests/gif_encode.rs` | Decodes generated GIFs and verifies composites, delays, delta frames |

## License

MIT. See [LICENSE](LICENSE).
