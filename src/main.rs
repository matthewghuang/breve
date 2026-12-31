use std::io::{IsTerminal, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use clap::{Args, Parser, Subcommand};

use breve::capture::list_displays;
use breve::geometry::{
    full_display_selection, parse_region, validate_local_region, DisplayInfo, Selection,
};
use breve::recording::{
    build_capture_spec, resolve_output_path, RecordConfig, RecordingSession, RecordingSummary,
};
use breve::ui::{run_interactive, InteractiveOptions, InteractiveOutcome};

/// Breve — record a screen or screen region straight to an optimized GIF.
#[derive(Parser, Debug)]
#[command(name = "breve", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    record: RecordArgs,
}

#[derive(Args, Debug, Clone)]
struct RecordArgs {
    /// Region in points: x,y,w,h relative to the selected display (top-left origin)
    #[arg(short = 'r', long = "region", value_name = "X,Y,W,H")]
    region: Option<String>,

    /// Display ID to capture (see `breve displays`); defaults to the main display
    #[arg(short = 'd', long = "display", value_name = "ID")]
    display: Option<u32>,

    /// Output GIF path (defaults to a timestamped file on the Desktop)
    #[arg(short = 'o', long = "output", value_name = "PATH")]
    output: Option<PathBuf>,

    /// Capture frame rate (1-50; GIF timing is in 10 ms steps)
    #[arg(long = "fps", default_value_t = 30, value_name = "N")]
    fps: u32,

    /// Maximum output width in pixels; 0 keeps native resolution
    #[arg(long = "max-width", default_value_t = 800, value_name = "PX")]
    max_width: u32,

    /// Do not capture the mouse cursor
    #[arg(long = "no-cursor", default_value_t = false)]
    no_cursor: bool,

    /// Highlight mouse clicks (macOS 15+)
    #[arg(long = "highlight-clicks", default_value_t = false)]
    highlight_clicks: bool,

    /// Disable ordered dithering (smaller files, more banding)
    #[arg(long = "no-dither", default_value_t = false)]
    no_dither: bool,

    /// Stop recording after this many seconds (default: until stopped)
    #[arg(long = "duration", value_name = "SECONDS")]
    duration: Option<f64>,

    /// Open the region picker once, record, and exit (default is the menu bar)
    #[arg(long = "select", default_value_t = false)]
    select: bool,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List displays with IDs, point bounds and pixel dimensions
    Displays,
    /// Record built-in animated content via ScreenCaptureKit and encode it
    Selftest {
        /// Output GIF path (defaults to ./breve-selftest.gif)
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,
        /// Number of seconds to capture
        #[arg(long = "duration", default_value_t = 1.5, value_name = "SECONDS")]
        duration: f64,
    },
}

impl RecordArgs {
    fn config(&self) -> Result<RecordConfig> {
        if self.fps == 0 || self.fps > 50 {
            bail!("--fps must be between 1 and 50 (GIF delays are quantized to 10 ms)");
        }
        if self.max_width > 16_384 {
            bail!("--max-width must be between 0 and 16384 (0 = native)");
        }
        if let Some(d) = self.duration {
            if !d.is_finite() || d <= 0.0 {
                bail!("--duration must be a positive number of seconds");
            }
            if d > 86_400.0 {
                bail!("--duration is limited to 24 hours");
            }
        }
        Ok(RecordConfig {
            fps: self.fps,
            max_width: if self.max_width == 0 {
                None
            } else {
                Some(self.max_width)
            },
            dither: !self.no_dither,
            show_cursor: !self.no_cursor,
            highlight_clicks: self.highlight_clicks,
        })
    }

    fn duration(&self) -> Option<Duration> {
        self.duration.map(Duration::from_secs_f64)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let interrupt = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&interrupt);
        if let Err(err) = ctrlc::set_handler(move || {
            flag.store(true, Ordering::SeqCst);
        }) {
            eprintln!("breve: failed to install signal handler: {err}");
            return ExitCode::from(1);
        }
    }

    let result = match cli.command {
        Some(Command::Displays) => {
            print_displays();
            Ok(())
        }
        Some(Command::Selftest { output, duration }) => {
            run_selftest(output, duration, Arc::clone(&interrupt))
        }
        None => run_record(cli.record, &interrupt),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("breve: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn print_displays() {
    let displays = list_displays();
    if displays.is_empty() {
        eprintln!("breve: no displays found");
        return;
    }
    println!(
        "{:<6} {:<5} {:<12} {:<14} {:<8}",
        "ID", "Main", "Points", "Pixels", "Scale"
    );
    for d in &displays {
        let (sx, _) = d.pixel_scale();
        println!(
            "{:<6} {:<5} {:<12} {:<14} {:.2}x",
            d.id,
            if d.is_main { "yes" } else { "no" },
            format!("{}x{}", d.bounds.width as u32, d.bounds.height as u32),
            format!("{}x{}", d.pixel_width, d.pixel_height),
            sx
        );
    }
}

fn find_display(display_id: Option<u32>) -> Result<DisplayInfo> {
    let displays = list_displays();
    if displays.is_empty() {
        bail!("no active displays found");
    }
    match display_id {
        Some(id) => displays
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| {
                anyhow!(
                    "display {id} not found (available: {})",
                    list_displays()
                        .iter()
                        .map(|d| d.id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
        None => displays
            .into_iter()
            .find(|d| d.is_main)
            .ok_or_else(|| anyhow!("no main display found")),
    }
}

fn selection_for_args(args: &RecordArgs, display: &DisplayInfo) -> Result<Selection> {
    match &args.region {
        None => Ok(full_display_selection(display)),
        Some(spec) => {
            let rect = parse_region(spec).map_err(|e| anyhow!(e))?;
            let local = validate_local_region(rect, display.bounds.width, display.bounds.height)
                .ok_or_else(|| {
                    anyhow!(
                        "region {spec} is outside display {} ({}x{} points)",
                        display.id,
                        display.bounds.width as u32,
                        display.bounds.height as u32
                    )
                })?;
            Ok(Selection {
                display_id: display.id,
                rect: local,
            })
        }
    }
}

fn run_record(args: RecordArgs, interrupt: &Arc<AtomicBool>) -> Result<()> {
    let config = args.config()?;
    if args.select && (args.region.is_some() || args.display.is_some()) {
        bail!("--select cannot be combined with --region or --display");
    }

    if args.region.is_none() && args.display.is_none() {
        let options = InteractiveOptions {
            record: config,
            output: args.output.clone(),
            duration: args.duration(),
        };
        if !args.select {
            return run_menu_bar(options, Arc::clone(interrupt));
        }
        match run_interactive(options, Arc::clone(interrupt))? {
            InteractiveOutcome::Canceled => {
                eprintln!("breve: selection canceled");
                return Ok(());
            }
            InteractiveOutcome::Recorded(summary) => {
                print_summary(&summary);
                // When launched from Finder there is no terminal output; show
                // the result in Finder instead.
                if !std::io::stdout().is_terminal() {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&summary.path)
                        .spawn();
                }
                return Ok(());
            }
        }
    }

    let display = find_display(args.display)?;
    let selection = selection_for_args(&args, &display)?;
    let spec = build_capture_spec(&display, selection, &config)?;
    let output = resolve_output_path(args.output.as_deref())?;
    let duration = args.duration();

    let session = RecordingSession::start(spec, config.dither, output)?;
    println!(
        "Recording {}x{} @ {} fps → {}",
        session.width(),
        session.height(),
        session.fps(),
        session.final_path().display()
    );
    println!("Press Ctrl-C to stop.");
    let summary = wait_and_finish(session, duration, interrupt.as_ref())?;
    print_summary(&summary);
    Ok(())
}

fn wait_and_finish(
    session: RecordingSession,
    duration: Option<Duration>,
    interrupt: &AtomicBool,
) -> Result<RecordingSummary> {
    let is_tty = unsafe { libc::isatty(libc::STDERR_FILENO) } == 1;
    let mut last_drawn = Duration::ZERO;
    loop {
        let elapsed = session.elapsed();
        if interrupt.load(Ordering::SeqCst) {
            break;
        }
        if let Some(limit) = duration {
            if elapsed >= limit {
                break;
            }
        }
        if session.capture_error().is_some() {
            break;
        }
        if is_tty && elapsed.saturating_sub(last_drawn) >= Duration::from_millis(100) {
            let tenths = (elapsed.as_millis() / 100) % 10;
            eprint!(
                "\r● REC {:02}:{:02}.{tenths}  (Ctrl-C to stop)",
                elapsed.as_secs() / 60,
                elapsed.as_secs() % 60
            );
            let _ = std::io::stderr().flush();
            last_drawn = elapsed;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if is_tty {
        eprint!("\r{:60}\r", "");
        let _ = std::io::stderr().flush();
    }
    session.finish()
}

fn print_summary(summary: &RecordingSummary) {
    let stats = &summary.stats;
    println!(
        "Saved {} ({:.2} MB)",
        summary.path.display(),
        summary.file_size as f64 / 1_048_576.0
    );
    println!(
        "  {}x{} · {} fps · {} frames · {:.2}s captured",
        summary.width,
        summary.height,
        summary.fps,
        stats.emitted_frames,
        summary.elapsed.as_secs_f64()
    );
    println!(
        "  {} palette builds · {:.2} ms/frame avg · finalized in {:.2} ms",
        stats.palette_builds,
        stats.average_frame_time().as_secs_f64() * 1000.0,
        stats.finalize_time.as_secs_f64() * 1000.0
    );
    if let Some(warning) = &summary.warning {
        eprintln!("breve: warning: {warning}");
    }
}

fn run_selftest(
    output: Option<PathBuf>,
    duration: f64,
    interrupt: Arc<AtomicBool>,
) -> Result<()> {
    let summary = breve::selftest::run(output, duration, interrupt)?;
    print_summary(&summary);
    println!("Selftest passed.");
    Ok(())
}
