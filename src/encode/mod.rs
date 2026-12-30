//! Streaming GIF encoder tuned for screen recordings.
//!
//! Frames arrive as RGB8, are quantized to a local palette, delta-encoded with
//! a transparent index and LZW-compressed immediately, so that stopping a
//! recording finalizes the file in milliseconds instead of re-encoding it.

pub mod quantize;

use std::borrow::Cow;
use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use gif::{DisposalMethod, Encoder, Frame, Repeat};

use self::quantize::{Histogram, Palette, MAX_PALETTE_COLORS, TRANSPARENT_INDEX};

/// Minimum GIF frame delay in centiseconds (20 ms). Browsers treat 0 and 1 as 100 ms.
pub const MIN_DELAY_CS: u32 = 2;
/// Upper bound for GIF frame delays (10 ms units).
pub const MAX_DELAY_CS: u32 = u16::MAX as u32;
/// Maximum GIF frame rate: delays are in 10 ms units, so 50 fps is exact.
pub const MAX_FPS: u32 = 50;
/// Default mean squared quantization error (per pixel) before rebuilding a palette.
pub const DEFAULT_PALETTE_ERROR_THRESHOLD: f64 = 100.0;

#[derive(Debug, Clone)]
pub struct GifConfig {
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub dither: bool,
    /// Mean squared RGB error over changed pixels that triggers a new palette.
    pub palette_error_threshold: f64,
}

impl GifConfig {
    pub fn new(width: u32, height: u32, fps: u32, dither: bool) -> Result<Self> {
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
            bail!("invalid GIF dimensions {width}x{height}");
        }
        if fps == 0 || fps > MAX_FPS {
            bail!("fps must be between 1 and {MAX_FPS}");
        }
        Ok(Self {
            width: width as u16,
            height: height as u16,
            fps,
            dither,
            palette_error_threshold: DEFAULT_PALETTE_ERROR_THRESHOLD,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct EncodeStats {
    pub width: u16,
    pub height: u16,
    pub input_frames: u64,
    pub emitted_frames: u64,
    pub palette_builds: u64,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub processing_time: Duration,
    pub finalize_time: Duration,
}

impl EncodeStats {
    /// Average time spent processing each input frame.
    pub fn average_frame_time(&self) -> Duration {
        if self.input_frames == 0 {
            return Duration::ZERO;
        }
        self.processing_time / self.input_frames as u32
    }
}

struct Pending {
    frame: Frame<'static>,
    #[allow(dead_code)]
    start_ts: f64,
}

/// Streaming GIF recorder. Feed frames in capture order; the file is complete
/// as soon as [`GifRecorder::finish`] returns.
pub struct GifRecorder<W: Write> {
    encoder: Encoder<W>,
    cfg: GifConfig,
    width: usize,
    height: usize,
    n_pixels: usize,
    prev: Vec<u8>,
    mask: Vec<u8>,
    hist: Histogram,
    palette: Option<Palette>,
    palette_gif: Vec<u8>,
    pending: Option<Pending>,
    first_ts: Option<f64>,
    last_ts: f64,
    emitted_cs: u64,
    has_prev: bool,
    stats: EncodeStats,
}

impl<W: Write> GifRecorder<W> {
    pub fn new(writer: W, cfg: GifConfig) -> Result<Self> {
        let width = cfg.width as usize;
        let height = cfg.height as usize;
        let n_pixels = width * height;

        let mut encoder = Encoder::new(writer, cfg.width, cfg.height, &[])
            .map_err(|e| anyhow!("failed to write GIF header: {e}"))?;
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| anyhow!("failed to write GIF loop extension: {e}"))?;

        let stats = EncodeStats {
            width: cfg.width,
            height: cfg.height,
            ..EncodeStats::default()
        };
        Ok(Self {
            encoder,
            cfg,
            width,
            height,
            n_pixels,
            prev: vec![0u8; n_pixels * 3],
            mask: vec![0u8; n_pixels],
            hist: Histogram::new(),
            palette: None,
            palette_gif: Vec::new(),
            pending: None,
            first_ts: None,
            last_ts: 0.0,
            emitted_cs: 0,
            has_prev: false,
            stats,
        })
    }

    pub fn config(&self) -> &GifConfig {
        &self.cfg
    }

    /// Queue a frame. `timestamp_secs` is any monotonically non-decreasing clock
    /// in seconds; only differences matter. Identical consecutive frames are
    /// folded into the previous frame's delay.
    pub fn push_frame(&mut self, rgb: &[u8], timestamp_secs: f64) -> Result<()> {
        if rgb.len() != self.n_pixels * 3 {
            bail!(
                "frame has {} bytes, expected {} ({}x{} RGB)",
                rgb.len(),
                self.n_pixels * 3,
                self.width,
                self.height
            );
        }
        if !timestamp_secs.is_finite() {
            bail!("frame timestamp is not finite");
        }
        let started = Instant::now();
        self.stats.input_frames += 1;
        self.stats.total_pixels += self.n_pixels as u64;

        let w = self.width;
        let h = self.height;

        // Establish the time base on the first frame and keep it monotonic.
        let ts = match self.first_ts {
            None => {
                self.first_ts = Some(timestamp_secs);
                timestamp_secs
            }
            Some(_) => timestamp_secs.max(self.last_ts),
        };
        self.last_ts = ts;

        self.hist.clear();
        let mut changed: u64 = 0;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (0usize, 0usize, w - 1, h - 1);
        let first_frame = !self.has_prev;

        if first_frame {
            for px in rgb.chunks_exact(3) {
                self.hist.add(px[0], px[1], px[2]);
            }
            self.mask.fill(1);
            changed = self.n_pixels as u64;
        } else {
            min_x = w;
            min_y = h;
            max_x = 0;
            max_y = 0;
            for (i, (cur, prev)) in rgb
                .chunks_exact(3)
                .zip(self.prev.chunks_exact(3))
                .enumerate()
            {
                if cur != prev {
                    self.mask[i] = 1;
                    self.hist.add(cur[0], cur[1], cur[2]);
                    changed += 1;
                    let x = i % w;
                    let y = i / w;
                    if x < min_x {
                        min_x = x;
                    }
                    if x > max_x {
                        max_x = x;
                    }
                    if y < min_y {
                        min_y = y;
                    }
                    if y > max_y {
                        max_y = y;
                    }
                } else {
                    self.mask[i] = 0;
                }
            }
            if changed == 0 {
                self.stats.processing_time += started.elapsed();
                return Ok(());
            }
        }

        // Rebuild the palette only when the current one drifts too far from the
        // colors actually being encoded in this frame.
        let need_palette = match &self.palette {
            None => true,
            Some(p) => {
                p.mean_error_for_histogram(&self.hist) > self.cfg.palette_error_threshold
            }
        };
        if need_palette {
            let palette = Palette::from_histogram(&self.hist, MAX_PALETTE_COLORS);
            self.palette_gif = palette.gif_table().to_vec();
            self.palette = Some(palette);
            self.stats.palette_builds += 1;
        }
        let palette = self.palette.as_ref().expect("palette set above");

        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let mut indices = vec![TRANSPARENT_INDEX; bw * bh];

        // Build the frame's index buffer: only changed pixels are written;
        // unchanged pixels keep the transparent index so decoders reuse the
        // previous canvas.
        for y in min_y..=max_y {
            let row = y * w;
            let dst_row = (y - min_y) * bw;
            for x in min_x..=max_x {
                let idx = row + x;
                if self.mask[idx] == 0 {
                    continue;
                }
                let o = idx * 3;
                let pi = palette.map_pixel_dither(
                    rgb[o],
                    rgb[o + 1],
                    rgb[o + 2],
                    x,
                    y,
                    self.cfg.dither,
                );
                indices[dst_row + (x - min_x)] = pi;
            }
        }

        let mut frame: Frame<'static> = Frame {
            left: min_x as u16,
            top: min_y as u16,
            width: bw as u16,
            height: bh as u16,
            buffer: Cow::Owned(indices),
            palette: Some(self.palette_gif.clone()),
            dispose: DisposalMethod::Keep,
            transparent: if first_frame {
                None
            } else {
                Some(TRANSPARENT_INDEX)
            },
            ..Frame::default()
        };
        frame.make_lzw_pre_encoded();

        // Write the previous frame now that this frame's timestamp gives its
        // exact display duration.
        if let Some(mut previous) = self.pending.take() {
            let delay = self.delay_until(ts);
            previous.frame.delay = delay;
            self.encoder
                .write_lzw_pre_encoded_frame(&previous.frame)
                .map_err(|e| anyhow!("failed to write GIF frame: {e}"))?;
            self.emitted_cs += u64::from(delay);
            self.stats.emitted_frames += 1;
        }

        self.pending = Some(Pending {
            frame,
            start_ts: ts,
        });
        self.prev.copy_from_slice(rgb);
        self.has_prev = true;
        self.stats.changed_pixels += changed;
        self.stats.processing_time += started.elapsed();
        Ok(())
    }

    /// Convert the pending frame's display duration into GIF centiseconds.
    fn delay_until(&self, ts: f64) -> u16 {
        let first = self.first_ts.unwrap_or(ts);
        let end_cs = (((ts - first) * 100.0).round().max(0.0)) as u64;
        let delay = end_cs
            .saturating_sub(self.emitted_cs)
            .max(u64::from(MIN_DELAY_CS));
        delay.min(u64::from(MAX_DELAY_CS)) as u16
    }

    /// Write the final pending frame, the GIF trailer, and return the writer.
    pub fn finish(mut self) -> Result<(W, EncodeStats)> {
        let started = Instant::now();
        let Some(mut pending) = self.pending.take() else {
            bail!("no frames were captured (is the screen locked or the captured content hidden?)");
        };
        let nominal_cs = ((100.0 / f64::from(self.cfg.fps)).round() as u32)
            .clamp(MIN_DELAY_CS, MAX_DELAY_CS) as u16;
        pending.frame.delay = nominal_cs;
        self.encoder
            .write_lzw_pre_encoded_frame(&pending.frame)
            .map_err(|e| anyhow!("failed to write final GIF frame: {e}"))?;
        self.stats.emitted_frames += 1;
        self.stats.finalize_time = started.elapsed();
        let writer = self
            .encoder
            .into_inner()
            .context("failed to finalize GIF stream")?;
        self.stats.finalize_time = started.elapsed();
        Ok((writer, self.stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_rejects_bad_parameters() {
        assert!(GifConfig::new(0, 10, 30, true).is_err());
        assert!(GifConfig::new(10, 0, 30, true).is_err());
        assert!(GifConfig::new(10, 10, 0, true).is_err());
        assert!(GifConfig::new(10, 10, 51, true).is_err());
        assert!(GifConfig::new(10, 10, 50, true).is_ok());
        assert!(GifConfig::new(10, 10, 1, false).is_ok());
    }

    #[test]
    fn push_frame_validates_buffer_size_and_timestamp() {
        let cfg = GifConfig::new(4, 4, 30, true).unwrap();
        let mut rec = GifRecorder::new(Vec::new(), cfg).unwrap();
        assert!(rec.push_frame(&[0u8; 47], 0.0).is_err());
        assert!(rec.push_frame(&[0u8; 48], f64::NAN).is_err());
    }

    #[test]
    fn finish_without_frames_fails() {
        let cfg = GifConfig::new(4, 4, 30, true).unwrap();
        let rec = GifRecorder::new(Vec::new(), cfg).unwrap();
        assert!(rec.finish().is_err());
    }
}
