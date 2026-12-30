//! End-to-end selftest: render an animated window in this process, capture it
//! through ScreenCaptureKit's current-process API (no TCC prompt) and encode a
//! GIF, then validate the result.

use std::cell::Cell;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use objc2::rc::Retained;
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEventMask,
    NSGraphicsContext, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGContext;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRect};

use crate::capture::{CaptureSource, CaptureSpec};
use crate::recording::{resolve_output_path, RecordingSession, RecordingSummary};

const DEMO_WIDTH: u32 = 480;
const DEMO_HEIGHT: u32 = 270;

struct DemoViewIvars {
    frame: Cell<u32>,
}

define_class!(
    // SAFETY: NSView subclass with main-thread-only state.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BreveDemoView"]
    #[ivars = DemoViewIvars]
    struct DemoView;

    impl DemoView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            self.render();
        }
    }
);

impl DemoView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DemoViewIvars {
            frame: Cell::new(0),
        });
        let frame = NSRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(f64::from(DEMO_WIDTH), f64::from(DEMO_HEIGHT)),
        );
        // SAFETY: NSView's initWithFrame: has this signature.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_frame(&self, frame: u32) {
        self.ivars().frame.set(frame);
    }

    fn render(&self) {
        let Some(gc) = NSGraphicsContext::currentContext() else {
            return;
        };
        let ctx = gc.CGContext();
        let ctx_ref = Some(&*ctx);
        let w = f64::from(DEMO_WIDTH);
        let h = f64::from(DEMO_HEIGHT);
        let n = self.ivars().frame.get();

        // Background gradient approximation: dark blue bands.
        CGContext::set_rgb_fill_color(ctx_ref, 0.06, 0.08, 0.14, 1.0);
        CGContext::fill_rect(
            ctx_ref,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h)),
        );
        for i in 0..12 {
            let t = i as f64 / 12.0;
            CGContext::set_rgb_fill_color(ctx_ref, 0.08 + t * 0.10, 0.10 + t * 0.12, 0.20 + t * 0.25, 1.0);
            CGContext::fill_rect(
                ctx_ref,
                CGRect::new(CGPoint::new(0.0, t * h), CGSize::new(w, h / 12.0 + 1.0)),
            );
        }

        // Grid lines to make motion and quantization easy to inspect.
        CGContext::set_rgb_stroke_color(ctx_ref, 1.0, 1.0, 1.0, 0.10);
        CGContext::set_line_width(ctx_ref, 1.0);
        for gx in (0..=DEMO_WIDTH).step_by(40) {
            CGContext::stroke_rect(
                ctx_ref,
                CGRect::new(CGPoint::new(f64::from(gx), 0.0), CGSize::new(0.0, h)),
            );
        }
        for gy in (0..=DEMO_HEIGHT).step_by(40) {
            CGContext::stroke_rect(
                ctx_ref,
                CGRect::new(CGPoint::new(0.0, f64::from(gy)), CGSize::new(w, 0.0)),
            );
        }

        // Moving orange disc.
        let cx = 40.0 + ((n * 7) % 360) as f64;
        let cy = 60.0 + ((n * 3) % 110) as f64;
        CGContext::set_rgb_fill_color(ctx_ref, 1.0, 0.55, 0.15, 1.0);
        CGContext::fill_ellipse_in_rect(
            ctx_ref,
            CGRect::new(CGPoint::new(cx, cy), CGSize::new(64.0, 64.0)),
        );

        // Bouncing cyan square.
        let sq_x = 20.0 + ((n * 5) % 400) as f64;
        let sq_y = 170.0 + ((n * 4) % 70) as f64;
        CGContext::set_rgb_fill_color(ctx_ref, 0.10, 0.85, 0.95, 1.0);
        CGContext::fill_rect(
            ctx_ref,
            CGRect::new(CGPoint::new(sq_x, sq_y), CGSize::new(32.0, 32.0)),
        );

        // Progress bar that sweeps across the bottom.
        let progress = (n % 120) as f64 / 120.0;
        CGContext::set_rgb_fill_color(ctx_ref, 0.20, 0.22, 0.28, 1.0);
        CGContext::fill_rect(
            ctx_ref,
            CGRect::new(CGPoint::new(20.0, 16.0), CGSize::new(w - 40.0, 12.0)),
        );
        CGContext::set_rgb_fill_color(ctx_ref, 0.35, 0.90, 0.45, 1.0);
        CGContext::fill_rect(
            ctx_ref,
            CGRect::new(
                CGPoint::new(20.0, 16.0),
                CGSize::new((w - 40.0) * progress, 12.0),
            ),
        );
    }
}

/// Run the selftest and return its summary after validating the GIF.
pub fn run(
    output: Option<PathBuf>,
    duration_secs: f64,
    interrupt: Arc<AtomicBool>,
) -> Result<RecordingSummary> {
    if !duration_secs.is_finite() || !(0.2..=30.0).contains(&duration_secs) {
        bail!("selftest --duration must be between 0.2 and 30 seconds");
    }
    let duration = Duration::from_secs_f64(duration_secs);
    let Some(mtm) = MainThreadMarker::new() else {
        bail!("selftest must run on the main thread");
    };

    let output_path = match output {
        Some(p) => resolve_output_path(Some(&p))?,
        None => std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("breve-selftest.gif"),
    };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    let frame = NSRect::new(
        CGPoint::new(80.0, 80.0),
        CGSize::new(f64::from(DEMO_WIDTH), f64::from(DEMO_HEIGHT)),
    );
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
        0.06, 0.08, 0.14, 1.0,
    )));
    unsafe { window.setReleasedWhenClosed(false) };
    let view = DemoView::new(mtm);
    window.setContentView(Some(&view));
    window.makeKeyAndOrderFront(None);
    view.setNeedsDisplay(true);
    view.displayIfNeeded();

    let window_id = window.windowNumber() as u32;
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    let spec = CaptureSpec {
        source: CaptureSource::Window {
            window_id,
            own_process: true,
        },
        output_width: DEMO_WIDTH,
        output_height: DEMO_HEIGHT,
        fps: 30,
        show_cursor: false,
        highlight_clicks: false,
    };
    let session = RecordingSession::start(spec, true, output_path.clone())?;

    let start = Instant::now();
    let mut frame_no: u32 = 0;
    while start.elapsed() < duration && !interrupt.load(Ordering::SeqCst) {
        let until = NSDate::dateWithTimeIntervalSinceNow(0.016);
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&until),
            unsafe { NSDefaultRunLoopMode },
            true,
        ) {
            app.sendEvent(&event);
        }
        frame_no = frame_no.wrapping_add(1);
        view.set_frame(frame_no);
        view.setNeedsDisplay(true);
        view.displayIfNeeded();
        if let Some(err) = session.capture_error() {
            let _ = session.finish();
            window.orderOut(None);
            return Err(anyhow!("selftest capture failed: {err}"));
        }
    }

    let summary = session
        .finish()
        .context("selftest produced no GIF (the display must be awake and unlocked)")?;
    window.orderOut(None);
    window.close();

    validate_gif(&summary)?;
    Ok(summary)
}

fn validate_gif(summary: &RecordingSummary) -> Result<()> {
    let file = File::open(&summary.path)
        .with_context(|| format!("re-opening {}", summary.path.display()))?;
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = opts
        .read_info(BufReader::new(file))
        .context("decoding selftest GIF header")?;
    if decoder.width() != summary.width as u16 || decoder.height() != summary.height as u16 {
        bail!(
            "selftest GIF is {}x{}, expected {}x{}",
            decoder.width(),
            decoder.height(),
            summary.width,
            summary.height
        );
    }
    let mut frames = 0u32;
    while decoder
        .read_next_frame()
        .context("decoding selftest GIF frames")?
        .is_some()
    {
        frames += 1;
    }
    if frames < 2 {
        bail!("selftest GIF contains only {frames} frame(s)");
    }
    if summary.stats.input_frames < 2 {
        bail!("selftest captured fewer than two frames");
    }
    Ok(())
}
