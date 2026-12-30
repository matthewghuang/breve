//! Encoder throughput benchmark.
//!
//! Run with: `cargo run --release --example bench`
//!
//! Generates 800x450 frames that resemble a screen recording: a mostly static
//! UI with a moving window, scrolling text band and a moving cursor.

use std::time::Instant;

use breve::encode::{GifConfig, GifRecorder};

const W: usize = 800;
const H: usize = 450;

fn make_base() -> Vec<u8> {
    let mut frame = vec![0u8; W * H * 3];
    // Background: subtle vertical gradient.
    for y in 0..H {
        let v = 28 + (y * 12 / H) as u8;
        for x in 0..W {
            let o = (y * W + x) * 3;
            frame[o] = v;
            frame[o + 1] = v + 2;
            frame[o + 2] = v + 6;
        }
    }
    // "Editor" window.
    for y in 40..410 {
        for x in 40..760 {
            let o = (y * W + x) * 3;
            frame[o] = 30;
            frame[o + 1] = 32;
            frame[o + 2] = 38;
        }
    }
    // Toolbar.
    for y in 40..88 {
        for x in 40..760 {
            let o = (y * W + x) * 3;
            frame[o] = 48;
            frame[o + 1] = 52;
            frame[o + 2] = 64;
        }
    }
    // Colored syntax-like stripes across the editor.
    let colors: [[u8; 3]; 6] = [
        [97, 175, 239],
        [198, 120, 221],
        [152, 195, 121],
        [229, 192, 123],
        [86, 182, 194],
        [224, 108, 117],
    ];
    for line in 0..26 {
        let y = 110 + line * 11;
        let mut x = 64;
        let mut n = 0;
        while x < 730 {
            let len = 24 + ((line * 37 + n * 53) % 110);
            let c = colors[(line + n) % colors.len()];
            for yy in y..(y + 5).min(H) {
                for xx in x..(x + len).min(738) {
                    let o = (yy * W + xx) * 3;
                    frame[o] = c[0];
                    frame[o + 1] = c[1];
                    frame[o + 2] = c[2];
                }
            }
            x += len + 10;
            n += 1;
        }
    }
    frame
}

fn fill_rect(frame: &mut [u8], x0: usize, y0: usize, w: usize, h: usize, color: [u8; 3]) {
    for y in y0..(y0 + h).min(H) {
        for x in x0..(x0 + w).min(W) {
            let o = (y * W + x) * 3;
            frame[o..o + 3].copy_from_slice(&color);
        }
    }
}

fn run_video_bench() {
    let frames = 90usize;
    let fps = 30u32;
    let mut recorder = GifRecorder::new(
        Vec::new(),
        GifConfig::new(W as u32, H as u32, fps, true).expect("valid config"),
    )
    .expect("recorder");
    let mut frame = vec![0u8; W * H * 3];
    let start = Instant::now();
    for i in 0..frames {
        for y in 0..H {
            for x in 0..W {
                let fx = x as f32;
                let fy = y as f32;
                let t = i as f32 * 0.3;
                let r = (128.0 + 120.0 * ((fx * 0.03 + t).sin() * 0.5 + 0.5)) as u8;
                let g = (128.0 + 120.0 * ((fy * 0.04 + t * 1.3).sin() * 0.5 + 0.5)) as u8;
                let b = (128.0 + 120.0 * (((fx + fy) * 0.02 + t * 0.7).sin() * 0.5 + 0.5)) as u8;
                let o = (y * W + x) * 3;
                frame[o] = r;
                frame[o + 1] = g;
                frame[o + 2] = b;
            }
        }
        recorder.push_frame(&frame, i as f64 / f64::from(fps)).expect("push");
    }
    let (bytes, stats) = recorder.finish().expect("finish");
    let wall = start.elapsed();
    println!("[full-frame changing content]");
    println!("frames: {} input, {} emitted", stats.input_frames, stats.emitted_frames);
    println!("palette builds: {}", stats.palette_builds);
    println!("frame processing: {:?} total, {:?}/frame", stats.processing_time, stats.average_frame_time());
    println!("finalize: {:?}", stats.finalize_time);
    println!("wall time: {:?} ({}x realtime for a {:.1}s clip)", wall, (frames as f64 / fps as f64) / wall.as_secs_f64(), frames as f64 / fps as f64);
    println!("output size: {:.2} MB", bytes.len() as f64 / 1_048_576.0);
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("video") {
        run_video_bench();
        return;
    }
    let frames = 300usize;
    let fps = 30u32;
    let base = make_base();
    let mut recorder = GifRecorder::new(
        Vec::new(),
        GifConfig::new(W as u32, H as u32, fps, true).expect("valid config"),
    )
    .expect("recorder");

    let mut frame = base.clone();
    let start = Instant::now();
    for i in 0..frames {
        frame.copy_from_slice(&base);

        // Moving floating window.
        let wx = 430 + (i * 3) % 220;
        let wy = 180 + (i % 90);
        fill_rect(&mut frame, wx, wy, 190, 130, [245, 245, 248]);
        fill_rect(&mut frame, wx, wy, 190, 22, [210, 212, 220]);
        fill_rect(&mut frame, wx + 12, wy + 40, 140, 6, [120, 124, 134]);
        fill_rect(&mut frame, wx + 12, wy + 58, 110, 6, [150, 154, 164]);
        fill_rect(&mut frame, wx + 12, wy + 76, 160, 6, [150, 154, 164]);

        // Scrolling text band inside the editor.
        let scroll_y = 90 + (i * 2) % 280;
        fill_rect(&mut frame, 56, scroll_y, 300, 8, [231, 233, 238]);

        // Cursor.
        let cx = 100 + (i * 7) % 600;
        let cy = 120 + (i * 3) % 260;
        fill_rect(&mut frame, cx, cy, 8, 12, [255, 255, 255]);

        recorder
            .push_frame(&frame, i as f64 / f64::from(fps))
            .expect("push frame");
    }
    let (bytes, stats) = recorder.finish().expect("finish");
    let wall = start.elapsed();

    println!("frames:          {} ({} input, {} emitted)", frames, stats.input_frames, stats.emitted_frames);
    println!("canvas:          {}x{}", stats.width, stats.height);
    println!("palette builds:  {}", stats.palette_builds);
    println!("frame processing: {:?} total, {:?}/frame", stats.processing_time, stats.average_frame_time());
    println!("finalize:        {:?}", stats.finalize_time);
    let clip_secs = frames as f64 / f64::from(fps);
    println!(
        "wall time:       {:?} ({:.1}x realtime for a {:.1}s clip at {} fps)",
        wall,
        clip_secs / wall.as_secs_f64(),
        clip_secs,
        fps
    );
    println!("output size:     {:.2} MB", bytes.len() as f64 / 1_048_576.0);
}
