//! ScreenCaptureKit capture session.
//!
//! A display (optionally a sub-region) or a single window is captured with
//! `SCStream`, scaled by ScreenCaptureKit to the requested output pixel size and
//! delivered as BGRA pixel buffers. Frames are converted to RGB8 on the sample
//! queue and pushed into a bounded channel so the encoder keeps up in real time.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, ClassType, DefinedClass};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayPixelsHigh, CGDisplayPixelsWide, CGError,
    CGGetOnlineDisplayList, CGMainDisplayID,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

use crate::geometry::{DisplayInfo, RectF};
use crate::permission::ensure_screen_recording_access;

/// `kCVPixelFormatType_32BGRA` ('BGRA').
const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;
/// Frames buffered in ScreenCaptureKit before it starts dropping.
const QUEUE_DEPTH: usize = 5;

/// What to capture.
#[derive(Debug, Clone)]
pub enum CaptureSource {
    Display {
        display_id: u32,
        /// Optional region in display-local Quartz points (x, y, width, height).
        source_rect: Option<[f64; 4]>,
        /// Exclude Breve's own windows (overlay, HUD) from the capture.
        exclude_own_windows: bool,
    },
    Window {
        window_id: u32,
        /// Query only this process's windows (no TCC permission needed).
        own_process: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CaptureSpec {
    pub source: CaptureSource,
    pub output_width: u32,
    pub output_height: u32,
    pub fps: u32,
    pub show_cursor: bool,
    pub highlight_clicks: bool,
}

#[derive(Debug)]
pub struct FrameMsg {
    pub rgb: Vec<u8>,
    pub timestamp: f64,
}

/// Enumerate online displays without requiring Screen Recording permission.
///
/// Online displays are listed even while the display is asleep or the session
/// is locked; capture itself still requires an awake, unlocked display.
pub fn list_displays() -> Vec<DisplayInfo> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count: u32 = 0;
    let err = unsafe {
        CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count)
    };
    if err != CGError(0) {
        return Vec::new();
    }
    let main_id = CGMainDisplayID();
    let count = (count as usize).min(ids.len());
    ids[..count]
        .iter()
        .map(|&id| {
            let b = CGDisplayBounds(id);
            DisplayInfo {
                id,
                bounds: RectF::new(
                    b.origin.x,
                    b.origin.y,
                    b.size.width,
                    b.size.height,
                ),
                pixel_width: CGDisplayPixelsWide(id) as u32,
                pixel_height: CGDisplayPixelsHigh(id) as u32,
                is_main: id == main_id,
            }
        })
        .collect()
}

/// Convert tightly packed BGRA rows (with optional row padding) to RGB8.
///
/// # Safety
/// `src` must be valid for reads of `height * bytes_per_row` bytes, with
/// `bytes_per_row >= width * 4`. `dst` must have at least `width * height * 3` bytes.
unsafe fn bgra_to_rgb(
    src: *const u8,
    bytes_per_row: usize,
    width: usize,
    height: usize,
    dst: &mut [u8],
) {
    debug_assert!(bytes_per_row >= width * 4);
    debug_assert!(dst.len() >= width * height * 3);
    let dst_start = dst.as_mut_ptr();
    for y in 0..height {
        let src_row = unsafe { src.add(y * bytes_per_row) };
        let dst_row = unsafe { dst_start.add(y * width * 3) };
        for x in 0..width {
            let p = unsafe { src_row.add(x * 4) };
            let d = unsafe { dst_row.add(x * 3) };
            unsafe {
                *d = *p.add(2);
                *d.add(1) = *p.add(1);
                *d.add(2) = *p.add(0);
            }
        }
    }
}

fn ns_error_message(error: &NSError) -> String {
    let desc = error.localizedDescription();
    desc.to_string()
}

/// A retained Objective-C pointer that can cross a channel. The pointed-to
/// ScreenCaptureKit objects are immutable, and ownership is transferred.
struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

fn get_shareable_content(own_process_only: bool) -> Result<Retained<SCShareableContent>> {
    if own_process_only {
        // macOS 14.4+ exposes the current process's windows without TCC consent.
        let responds: bool = unsafe {
            msg_send![
                SCShareableContent::class(),
                respondsToSelector: sel!(getCurrentProcessShareableContentWithCompletionHandler:)
            ]
        };
        if !responds {
            bail!("own-process capture requires macOS 14.4 or newer");
        }
    }
    let (tx, rx) = mpsc::channel::<Result<SendPtr<SCShareableContent>, String>>();
    let block: RcBlock<dyn Fn(*mut SCShareableContent, *mut NSError)> =
        RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if !error.is_null() {
                Err(ns_error_message(unsafe { &*error }))
            } else if content.is_null() {
                Err("ScreenCaptureKit returned no shareable content".to_string())
            } else {
                // The callback's argument may be autoreleased; retain it
                // before escaping the callback.
                match unsafe { Retained::retain(content) } {
                    Some(retained) => Ok(SendPtr(Retained::into_raw(retained))),
                    None => Err("failed to retain shareable content".to_string()),
                }
            };
            let _ = tx.send(result);
        });
    unsafe {
        if own_process_only {
            SCShareableContent::getCurrentProcessShareableContentWithCompletionHandler(&block);
        } else {
            SCShareableContent::getShareableContentWithCompletionHandler(&block);
        }
    }
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(ptr)) => unsafe {
            Retained::from_raw(ptr.0).ok_or_else(|| anyhow!("shareable content was null"))
        },
        Ok(Err(msg)) => Err(anyhow!("failed to query screen content: {msg}")),
        Err(_) => Err(anyhow!("timed out querying screen content")),
    }
}

fn start_capture(stream: &SCStream) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let block: RcBlock<dyn Fn(*mut NSError)> = RcBlock::new(move |error: *mut NSError| {
        let msg = if error.is_null() {
            None
        } else {
            Some(ns_error_message(unsafe { &*error }))
        };
        let _ = tx.send(msg);
    });
    unsafe {
        stream.startCaptureWithCompletionHandler(Some(&block));
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => Ok(()),
        Ok(Some(msg)) => Err(anyhow!("starting capture failed: {msg}")),
        Err(_) => Err(anyhow!("timed out waiting for capture to start")),
    }
}

fn stop_capture(stream: &SCStream) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let block: RcBlock<dyn Fn(*mut NSError)> = RcBlock::new(move |error: *mut NSError| {
        let msg = if error.is_null() {
            None
        } else {
            Some(ns_error_message(unsafe { &*error }))
        };
        let _ = tx.send(msg);
    });
    unsafe {
        stream.stopCaptureWithCompletionHandler(Some(&block));
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => Ok(()),
        Ok(Some(msg)) => Err(anyhow!("stopping capture failed: {msg}")),
        Err(_) => Err(anyhow!("timed out waiting for capture to stop")),
    }
}

struct CaptureOutputIvars {
    tx: Arc<Mutex<Option<SyncSender<FrameMsg>>>>,
    error: Arc<Mutex<Option<String>>>,
    frames: Arc<AtomicU64>,
    width: usize,
    height: usize,
    fps: f64,
    last_ts: Mutex<f64>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this class owns only
    // thread-safe Rust state.
    #[unsafe(super(NSObject))]
    #[ivars = CaptureOutputIvars]
    struct CaptureOutput;

    unsafe impl NSObjectProtocol for CaptureOutput {}

    unsafe impl SCStreamOutput for CaptureOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            of_type: SCStreamOutputType,
        ) {
            if of_type == SCStreamOutputType::Screen {
                self.process_screen_sample(sample_buffer);
            }
        }
    }

    unsafe impl SCStreamDelegate for CaptureOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            self.set_error(format!("capture stream stopped: {}", ns_error_message(error)));
        }
    }
);

impl CaptureOutput {
    fn new(
        tx: Arc<Mutex<Option<SyncSender<FrameMsg>>>>,
        error: Arc<Mutex<Option<String>>>,
        frames: Arc<AtomicU64>,
        width: usize,
        height: usize,
        fps: f64,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(CaptureOutputIvars {
            tx,
            error,
            frames,
            width,
            height,
            fps,
            last_ts: Mutex::new(0.0),
        });
        // SAFETY: NSObject's init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    fn set_error(&self, msg: String) {
        let mut slot = self.ivars().error.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(msg);
        }
    }

    fn process_screen_sample(&self, sample_buffer: &CMSampleBuffer) {
        let ivars = self.ivars();

        // SAFETY: image_buffer returns a retained reference when present.
        let Some(image) = (unsafe { sample_buffer.image_buffer() }) else {
            return;
        };
        let pixel_format = CVPixelBufferGetPixelFormatType(&image);
        if pixel_format != PIXEL_FORMAT_BGRA {
            self.set_error(format!(
                "unexpected pixel format 0x{pixel_format:08x} (expected 32BGRA)"
            ));
            return;
        }
        let width = CVPixelBufferGetWidth(&image);
        let height = CVPixelBufferGetHeight(&image);
        if width != ivars.width || height != ivars.height {
            self.set_error(format!(
                "unexpected frame size {width}x{height} (expected {}x{})",
                ivars.width, ivars.height
            ));
            return;
        }
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: read-only lock; unlocked by the guard below.
        let lock_status = unsafe { CVPixelBufferLockBaseAddress(&image, flags) };
        if lock_status != 0 {
            self.set_error(format!("CVPixelBufferLockBaseAddress failed: {lock_status}"));
            return;
        }
        struct UnlockGuard<'a>(&'a CVPixelBuffer);
        impl Drop for UnlockGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: balanced with the read-only lock above.
                let _ = unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
            }
        }
        let _guard = UnlockGuard(&image);
        let bytes_per_row = CVPixelBufferGetBytesPerRow(&image);
        let base = CVPixelBufferGetBaseAddress(&image) as *const u8;
        if base.is_null() || bytes_per_row < width * 4 {
            self.set_error("pixel buffer has no accessible base address".to_string());
            return;
        }

        // BGRA -> RGB8 copy. The source is tightly packed in x; rows may have
        // padding, which `bytes_per_row` accounts for.
        let mut rgb = vec![0u8; width * height * 3];
        unsafe { bgra_to_rgb(base, bytes_per_row, width, height, &mut rgb) };

        // Timestamp: prefer the display timestamp from the sample buffer; if
        // it is invalid, advance by one nominal frame interval.
        let pts = unsafe { sample_buffer.presentation_time_stamp() };
        let pts_value = pts.value;
        let pts_timescale = pts.timescale;
        let pts_valid = pts_timescale > 0 && pts_value >= 0;
        let ts = {
            let mut last = ivars.last_ts.lock().unwrap_or_else(|p| p.into_inner());
            if pts_valid {
                let t = pts_value as f64 / f64::from(pts_timescale);
                *last = t;
                t
            } else {
                let next = *last + 1.0 / ivars.fps.max(1.0);
                *last = next;
                next
            }
        };
        ivars.frames.fetch_add(1, Ordering::Relaxed);
        let sender = ivars
            .tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(sender) = sender {
            // Block briefly rather than dropping frames while the encoder is
            // keeping up; ScreenCaptureKit applies backpressure in turn.
            let _ = sender.send(FrameMsg {
                rgb,
                timestamp: ts,
            });
        }
    }
}

/// A running ScreenCaptureKit stream that delivers converted frames.
pub struct CaptureSession {
    stream: Option<Retained<SCStream>>,
    output: Option<Retained<CaptureOutput>>,
    queue: Option<DispatchRetained<DispatchQueue>>,
    tx_slot: Arc<Mutex<Option<SyncSender<FrameMsg>>>>,
    error: Arc<Mutex<Option<String>>>,
    frames: Arc<AtomicU64>,
    stopped: bool,
}

impl CaptureSession {
    /// Start capturing. Frames are sent to `tx`; the receiver should be drained
    /// concurrently (a bounded channel provides backpressure).
    pub fn start(spec: CaptureSpec, tx: SyncSender<FrameMsg>) -> Result<Self> {
        if spec.output_width == 0
            || spec.output_height == 0
            || spec.output_width > u32::from(u16::MAX)
            || spec.output_height > u32::from(u16::MAX)
        {
            bail!(
                "invalid capture size {}x{}",
                spec.output_width,
                spec.output_height
            );
        }
        if spec.fps == 0 || spec.fps > 240 {
            bail!("invalid capture fps {}", spec.fps);
        }

        let own_process_only = matches!(
            spec.source,
            CaptureSource::Window {
                own_process: true,
                ..
            }
        );
        if !own_process_only {
            ensure_screen_recording_access()?;
        }
        let content = get_shareable_content(own_process_only)?;

        // Build the content filter.
        let filter = match &spec.source {
            CaptureSource::Display {
                display_id,
                exclude_own_windows,
                ..
            } => {
                let display = unsafe { content.displays() }
                    .to_vec()
                    .into_iter()
                    .find(|d| unsafe { d.displayID() } == *display_id)
                    .ok_or_else(|| anyhow!("display {display_id} was not found"))?;

                let excluded: Vec<Retained<SCWindow>> = if *exclude_own_windows {
                    let my_pid = std::process::id() as i32;
                    unsafe { content.windows() }
                        .to_vec()
                        .into_iter()
                        .filter(|w| {
                            unsafe { w.owningApplication() }
                                .map(|app| unsafe { app.processID() } == my_pid)
                                .unwrap_or(false)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let excluded = NSArray::from_retained_slice(&excluded);
                unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &excluded,
                    )
                }
            }
            CaptureSource::Window { window_id, .. } => {
                let window = unsafe { content.windows() }
                    .to_vec()
                    .into_iter()
                    .find(|w| unsafe { w.windowID() } == *window_id)
                    .ok_or_else(|| anyhow!("window {window_id} was not found"))?;
                unsafe {
                    SCContentFilter::initWithDesktopIndependentWindow(
                        SCContentFilter::alloc(),
                        &window,
                    )
                }
            }
        };
        let config = unsafe { SCStreamConfiguration::new() };
        let frame_interval = unsafe { CMTime::new(1, spec.fps as i32) };
        unsafe {
            config.setWidth(spec.output_width as usize);
            config.setHeight(spec.output_height as usize);
            config.setPixelFormat(PIXEL_FORMAT_BGRA);
            config.setMinimumFrameInterval(frame_interval);
            config.setQueueDepth(QUEUE_DEPTH as isize);
            config.setShowsCursor(spec.show_cursor);
            config.setCapturesAudio(false);
            config.setScalesToFit(true);
        }
        if let CaptureSource::Display {
            source_rect: Some(rect),
            ..
        } = &spec.source
        {
            let cg_rect = CGRect::new(
                CGPoint::new(rect[0], rect[1]),
                CGSize::new(rect[2], rect[3]),
            );
            unsafe { config.setSourceRect(cg_rect) };
        }
        if spec.highlight_clicks {
            let responds: bool = unsafe {
                msg_send![&*config, respondsToSelector: sel!(setShowMouseClicks:)]
            };
            if responds {
                // macOS 15.0+.
                unsafe { config.setShowMouseClicks(true) };
            }
        }
        let tx_slot = Arc::new(Mutex::new(Some(tx)));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let frames = Arc::new(AtomicU64::new(0));
        let output = CaptureOutput::new(
            Arc::clone(&tx_slot),
            Arc::clone(&error),
            Arc::clone(&frames),
            spec.output_width as usize,
            spec.output_height as usize,
            f64::from(spec.fps),
        );

        let delegate = ProtocolObject::<dyn SCStreamDelegate>::from_ref(&*output);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(delegate),
            )
        };
        let queue = DispatchQueue::new("com.breve.capture", None);
        let output_proto = ProtocolObject::<dyn SCStreamOutput>::from_ref(&*output);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    output_proto,
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|err| anyhow!("failed to add stream output: {}", ns_error_message(&err)))?;
        }
        if let Err(err) = start_capture(&stream) {
            // Tear down the partially configured stream.
            let proto = ProtocolObject::<dyn SCStreamOutput>::from_ref(&*output);
            let _ = unsafe {
                stream.removeStreamOutput_type_error(proto, SCStreamOutputType::Screen)
            };
            *tx_slot.lock().unwrap_or_else(|p| p.into_inner()) = None;
            return Err(err);
        }
        Ok(Self {
            stream: Some(stream),
            output: Some(output),
            queue: Some(queue),
            tx_slot,
            error,
            frames,
            stopped: false,
        })
    }

    /// Latest fatal capture error, if any.
    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Number of frames converted and forwarded so far.
    pub fn frames_received(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Stop the stream, drain queued callbacks and close the frame channel.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        let stream = self.stream.take();
        if let Some(stream) = stream.as_ref() {
            if let Err(err) = stop_capture(stream) {
                self.set_error(format!("{err}"));
            }
            if let Some(output) = self.output.take() {
                let proto = ProtocolObject::<dyn SCStreamOutput>::from_ref(&*output);
                let _ = unsafe {
                    stream.removeStreamOutput_type_error(proto, SCStreamOutputType::Screen)
                };
            }
            // Wait for any in-flight sample callback to finish before closing
            // the sender, so no frame is lost or sent after shutdown begins.
            if let Some(queue) = self.queue.take() {
                queue.exec_sync(|| {});
            }
        }
        // Closing the sender ends the encoder's receive loop.
        *self.tx_slot.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.output.take();
        drop(stream);
    }

    fn set_error(&self, msg: String) {
        let mut slot = self.error.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(msg);
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgb_handles_row_padding() {
        let width = 3usize;
        let height = 2usize;
        let bytes_per_row = 16usize; // 12 bytes of pixels + 4 bytes padding
        let mut src = vec![0xEEu8; bytes_per_row * height];
        let pixels: [[u8; 4]; 6] = [
            [10, 20, 30, 255],   // B,G,R,A -> RGB(30,20,10)
            [1, 2, 3, 255],      // RGB(3,2,1)
            [200, 100, 50, 255], // RGB(50,100,200)
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [11, 22, 33, 255],   // RGB(33,22,11)
        ];
        for (i, px) in pixels.iter().enumerate() {
            let row = i / width;
            let col = i % width;
            let off = row * bytes_per_row + col * 4;
            src[off..off + 4].copy_from_slice(px);
        }
        let mut dst = vec![0u8; width * height * 3];
        unsafe { bgra_to_rgb(src.as_ptr(), bytes_per_row, width, height, &mut dst) };
        let expected = [
            30, 20, 10, 3, 2, 1, 50, 100, 200, 0, 0, 0, 255, 255, 255, 33, 22, 11,
        ];
        assert_eq!(dst, expected);
    }
}
