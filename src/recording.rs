//! Recording session: ScreenCaptureKit frames -> bounded channel -> GIF encoder.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::capture::{CaptureSession, CaptureSpec, FrameMsg};
use crate::encode::{EncodeStats, GifConfig, GifRecorder};
use crate::geometry::{region_pixel_size, scaled_output_size, DisplayInfo, Selection};

/// Capacity of the capture -> encoder frame channel. Each frame is held as RGB8;
/// a small bound keeps latency low and applies backpressure to capture.
const FRAME_CHANNEL_CAPACITY: usize = 4;
const WRITE_BUFFER_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub fps: u32,
    /// Downscale output so its width is at most this many pixels.
    /// `None` keeps native capture pixels.
    pub max_width: Option<u32>,
    pub dither: bool,
    pub show_cursor: bool,
    pub highlight_clicks: bool,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            fps: 30,
            max_width: Some(800),
            dither: true,
            show_cursor: true,
            highlight_clicks: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordingSummary {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub elapsed: Duration,
    pub stats: EncodeStats,
    pub file_size: u64,
    pub warning: Option<String>,
}

struct EncoderThreadOutcome {
    stats: EncodeStats,
}

pub struct RecordingSession {
    capture: Option<CaptureSession>,
    encoder: Option<JoinHandle<Result<EncoderThreadOutcome>>>,
    temp_path: PathBuf,
    final_path: PathBuf,
    stop: Arc<AtomicBool>,
    started_at: Instant,
    width: u32,
    height: u32,
    fps: u32,
    finished: bool,
}

/// Compute the capture geometry (source rect + output pixel size) for a selection.
pub fn build_capture_spec(
    display: &DisplayInfo,
    selection: Selection,
    cfg: &RecordConfig,
) -> Result<CaptureSpec> {
    if selection.display_id != display.id {
        bail!("selection does not belong to the requested display");
    }
    let (pixel_w, pixel_h) = region_pixel_size(display, selection.rect);
    let (out_w, out_h) = scaled_output_size(pixel_w, pixel_h, cfg.max_width);
    GifConfig::new(out_w, out_h, cfg.fps, cfg.dither)?;

    let display_local = crate::geometry::RectF::new(
        0.0,
        0.0,
        display.bounds.width,
        display.bounds.height,
    );
    let covered = selection.rect.intersect(display_local);
    let full_display = covered.width >= display.bounds.width - 0.01
        && covered.height >= display.bounds.height - 0.01;
    let source_rect = if full_display {
        None
    } else {
        Some([
            selection.rect.x,
            selection.rect.y,
            selection.rect.width,
            selection.rect.height,
        ])
    };

    Ok(CaptureSpec {
        source: crate::capture::CaptureSource::Display {
            display_id: display.id,
            source_rect,
            exclude_own_windows: true,
        },
        output_width: out_w,
        output_height: out_h,
        fps: cfg.fps,
        show_cursor: cfg.show_cursor,
        highlight_clicks: cfg.highlight_clicks,
    })
}

impl RecordingSession {
    /// Open the output file, start the encoder thread and start capture.
    pub fn start(spec: CaptureSpec, dither: bool, final_path: PathBuf) -> Result<Self> {
        let width = spec.output_width;
        let height = spec.output_height;
        let fps = spec.fps;

        if let Some(parent) = final_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating output directory {}", parent.display()))?;
            }
        }
        let temp_path = temp_path_for(&final_path);
        let file = File::create(&temp_path)
            .with_context(|| format!("creating output file {}", temp_path.display()))?;

        let gif_cfg = GifConfig::new(width, height, fps, dither)?;
        let (tx, rx) = sync_channel::<FrameMsg>(FRAME_CHANNEL_CAPACITY);
        let encoder = thread::Builder::new()
            .name("breve-encoder".into())
            .spawn(move || run_encoder(rx, file, gif_cfg))
            .context("spawning encoder thread")?;

        let started_at = Instant::now();
        let capture = match CaptureSession::start(spec, tx) {
            Ok(c) => c,
            Err(err) => {
                // Dropping `tx` inside start closes the channel; join the encoder
                // so no thread outlives the session, then remove the temp file.
                let _ = encoder.join();
                let _ = fs::remove_file(&temp_path);
                return Err(err);
            }
        };

        Ok(Self {
            capture: Some(capture),
            encoder: Some(encoder),
            temp_path,
            final_path,
            stop: Arc::new(AtomicBool::new(false)),
            started_at,
            width,
            height,
            fps,
            finished: false,
        })
    }

    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    /// Latest fatal capture error reported by ScreenCaptureKit, if any.
    pub fn capture_error(&self) -> Option<String> {
        self.capture.as_ref().and_then(|c| c.error())
    }

    /// Stop capture, flush the encoder, finalize and atomically move the GIF
    /// into place. Returns an error (and removes the temp file) if no frames
    /// were captured or encoding failed.
    pub fn finish(mut self) -> Result<RecordingSummary> {
        self.finished = true;
        let elapsed = self.started_at.elapsed();

        let mut warning = None;
        if let Some(mut capture) = self.capture.take() {
            if let Some(err) = capture.error() {
                warning = Some(err);
            }
            capture.stop();
        }

        let handle = self.encoder.take().expect("encoder thread present");
        let joined = handle
            .join()
            .map_err(|_| anyhow!("encoder thread panicked"))?;

        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = fs::remove_file(&self.temp_path);
                return Err(err);
            }
        };

        if let Err(err) = fs::rename(&self.temp_path, &self.final_path) {
            let _ = fs::remove_file(&self.temp_path);
            return Err(err).with_context(|| {
                format!(
                    "moving finished GIF to {}",
                    self.final_path.display()
                )
            });
        }
        let file_size = fs::metadata(&self.final_path).map(|m| m.len()).unwrap_or(0);

        Ok(RecordingSummary {
            path: self.final_path.clone(),
            width: self.width,
            height: self.height,
            fps: self.fps,
            elapsed,
            stats: outcome.stats,
            file_size,
            warning,
        })
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(mut capture) = self.capture.take() {
            capture.stop();
        }
        if let Some(handle) = self.encoder.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.temp_path);
    }
}

fn run_encoder(
    rx: Receiver<FrameMsg>,
    file: File,
    cfg: GifConfig,
) -> Result<EncoderThreadOutcome> {
    let writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
    let mut recorder = GifRecorder::new(writer, cfg)?;
    while let Ok(msg) = rx.recv() {
        recorder.push_frame(&msg.rgb, msg.timestamp)?;
    }
    let (mut writer, stats) = recorder.finish()?;
    writer.flush().context("flushing GIF output")?;
    Ok(EncoderThreadOutcome { stats })
}

fn temp_path_for(final_path: &Path) -> PathBuf {
    let parent = final_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut name = OsString::from(".");
    name.push(final_path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("out.gif")));
    name.push(".partial");
    parent.join(name)
}

/// Resolve the output path: an explicit path, a directory, or a timestamped
/// name on the Desktop.
pub fn resolve_output_path(requested: Option<&Path>) -> Result<PathBuf> {
    match requested {
        Some(path) => {
            if path.is_dir() {
                return Ok(unique_path(path.join(default_file_name())));
            }
            let mut path = path.to_path_buf();
            if path.extension().is_none() {
                path.set_extension("gif");
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && parent.exists() && !parent.is_dir() {
                    bail!("output directory {} is not a directory", parent.display());
                }
            }
            Ok(path)
        }
        None => {
            let dir = default_output_dir();
            Ok(unique_path(dir.join(default_file_name())))
        }
    }
}

fn default_output_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let desktop = PathBuf::from(home).join("Desktop");
        if desktop.is_dir() {
            return desktop;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn default_file_name() -> String {
    let (date, time) = local_timestamp();
    format!("Breve {date} at {time}.gif")
}

fn local_timestamp() -> (String, String) {
    // SAFETY: localtime_r writes into the provided struct and is thread-safe.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return ("unknown-date".to_string(), "unknown-time".to_string());
        }
        (
            format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
            format!("{:02}.{:02}.{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec),
        )
    }
}

fn unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Breve".to_string());
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "gif".to_string());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for n in 2..10_000u32 {
        let candidate = parent.join(format!("{stem} {n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::RectF;

    fn display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            bounds: RectF::new(0.0, 0.0, 1440.0, 900.0),
            pixel_width: 2880,
            pixel_height: 1800,
            is_main: true,
        }
    }

    #[test]
    fn capture_spec_scales_retina_region_to_max_width() {
        let d = display();
        let sel = Selection {
            display_id: 1,
            rect: RectF::new(100.0, 100.0, 720.0, 450.0),
        };
        let cfg = RecordConfig::default();
        let spec = build_capture_spec(&d, sel, &cfg).unwrap();
        assert_eq!((spec.output_width, spec.output_height), (800, 500));
        assert_eq!(spec.fps, 30);
        match spec.source {
            crate::capture::CaptureSource::Display {
                display_id,
                source_rect,
                exclude_own_windows,
            } => {
                assert_eq!(display_id, 1);
                assert_eq!(source_rect, Some([100.0, 100.0, 720.0, 450.0]));
                assert!(exclude_own_windows);
            }
            _ => panic!("expected display source"),
        }
    }

    #[test]
    fn capture_spec_full_display_omits_source_rect() {
        let d = display();
        let sel = Selection {
            display_id: 1,
            rect: RectF::new(0.0, 0.0, 1440.0, 900.0),
        };
        let cfg = RecordConfig {
            max_width: None,
            ..RecordConfig::default()
        };
        let spec = build_capture_spec(&d, sel, &cfg).unwrap();
        assert_eq!((spec.output_width, spec.output_height), (2880, 1800));
        match spec.source {
            crate::capture::CaptureSource::Display { source_rect, .. } => {
                assert_eq!(source_rect, None);
            }
            _ => panic!("expected display source"),
        }
    }

    #[test]
    fn temp_path_is_hidden_next_to_output() {
        let p = temp_path_for(Path::new("/tmp/out.gif"));
        assert_eq!(p, PathBuf::from("/tmp/.out.gif.partial"));
        let p = temp_path_for(Path::new("out.gif"));
        assert_eq!(p, PathBuf::from("./.out.gif.partial"));
    }

    #[test]
    fn resolve_output_path_adds_gif_extension() {
        let dir = std::env::temp_dir().join(format!("breve-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = resolve_output_path(Some(&dir.join("clip"))).unwrap();
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("gif"));
        // Existing directory gets the default timestamped name.
        let in_dir = resolve_output_path(Some(&dir)).unwrap();
        assert_eq!(in_dir.parent(), Some(dir.as_path()));
        assert_eq!(in_dir.extension().and_then(|e| e.to_str()), Some("gif"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_path_appends_counter() {
        let dir = std::env::temp_dir().join(format!("breve-unique-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("Breve.gif");
        fs::write(&first, b"x").unwrap();
        let second = unique_path(first.clone());
        assert_ne!(second, first);
        assert_eq!(second.file_name().unwrap().to_str().unwrap(), "Breve 2.gif");
        let _ = fs::remove_dir_all(&dir);
    }
}
