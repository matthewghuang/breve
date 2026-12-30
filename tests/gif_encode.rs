use std::io::Cursor;

use breve::encode::{GifConfig, GifRecorder};
use gif::{DecodeOptions, DisposalMethod, Repeat};

struct DecodedFrame {
    delay: u16,
    dispose: DisposalMethod,
    transparent: Option<u8>,
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    buffer: Vec<u8>,
    palette: Vec<u8>,
}

struct Decoded {
    width: u16,
    height: u16,
    repeat: Repeat,
    frames: Vec<DecodedFrame>,
    canvas_rgb: Vec<Vec<u8>>,
}

fn decode(bytes: &[u8]) -> Decoded {
    let mut opts = DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = opts.read_info(Cursor::new(bytes.to_vec())).expect("valid GIF header");
    let width = decoder.width();
    let height = decoder.height();
    let repeat = decoder.repeat();
    let global_palette = decoder.global_palette().map(|p| p.to_vec());
    let mut frames = Vec::new();
    while let Some(frame) = decoder.read_next_frame().expect("valid GIF frame") {
        let palette = frame
            .palette
            .clone()
            .or_else(|| global_palette.clone())
            .expect("frame palette");
        frames.push(DecodedFrame {
            delay: frame.delay,
            dispose: frame.dispose,
            transparent: frame.transparent,
            left: frame.left,
            top: frame.top,
            width: frame.width,
            height: frame.height,
            buffer: frame.buffer.to_vec(),
            palette,
        });
    }

    let mut canvas = vec![0u8; usize::from(width) * usize::from(height) * 3];
    let mut canvas_rgb = Vec::with_capacity(frames.len());
    for f in &frames {
        for y in 0..usize::from(f.height) {
            for x in 0..usize::from(f.width) {
                let idx = f.buffer[y * usize::from(f.width) + x];
                if Some(idx) == f.transparent {
                    continue;
                }
                let cx = usize::from(f.left) + x;
                let cy = usize::from(f.top) + y;
                let dst = (cy * usize::from(width) + cx) * 3;
                let src = usize::from(idx) * 3;
                canvas[dst..dst + 3].copy_from_slice(&f.palette[src..src + 3]);
            }
        }
        canvas_rgb.push(canvas.clone());
    }
    Decoded {
        width,
        height,
        repeat,
        frames,
        canvas_rgb,
    }
}

fn solid_frame(w: usize, h: usize, bg: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 3);
    for _ in 0..w * h {
        out.extend_from_slice(&bg);
    }
    out
}

fn fill_rect(frame: &mut [u8], w: usize, x: usize, y: usize, rw: usize, rh: usize, color: [u8; 3]) {
    for yy in y..y + rh {
        for xx in x..x + rw {
            let o = (yy * w + xx) * 3;
            frame[o..o + 3].copy_from_slice(&color);
        }
    }
}

fn pixel(frame: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] {
    let o = (y * w + x) * 3;
    [frame[o], frame[o + 1], frame[o + 2]]
}

fn assert_close(actual: [u8; 3], expected: [u8; 3], tolerance: i32, what: &str) {
    for ch in 0..3 {
        let diff = (i32::from(actual[ch]) - i32::from(expected[ch])).abs();
        assert!(
            diff <= tolerance,
            "{what}: channel {ch} differs by {diff} (got {actual:?}, expected {expected:?})"
        );
    }
}

#[test]
fn encodes_moving_square_with_delta_frames() {
    let w = 128usize;
    let h = 80usize;
    let bg = [240u8, 240, 240];
    let red = [220u8, 30, 30];
    let blue = [20u8, 60, 220];

    let mut recorder =
        GifRecorder::new(Vec::new(), GifConfig::new(w as u32, h as u32, 30, true).unwrap()).unwrap();

    let mut frames_rgb = Vec::new();
    for i in 0..8usize {
        let mut frame = solid_frame(w, h, bg);
        fill_rect(&mut frame, w, 8 + i * 4, 10, 24, 24, red);
        fill_rect(&mut frame, w, 90, 40 + i * 2, 16, 16, blue);
        recorder.push_frame(&frame, i as f64 / 30.0).unwrap();
        frames_rgb.push(frame);
    }
    let (bytes, stats) = recorder.finish().unwrap();

    assert_eq!(stats.input_frames, 8);
    assert_eq!(stats.emitted_frames, 8);
    assert_eq!(stats.width, w as u16);
    assert_eq!(stats.height, h as u16);

    let decoded = decode(&bytes);
    assert_eq!(decoded.width, w as u16);
    assert_eq!(decoded.height, h as u16);
    assert_eq!(decoded.repeat, Repeat::Infinite);
    assert_eq!(decoded.frames.len(), 8);

    // First frame covers the full canvas without transparency.
    assert_eq!(decoded.frames[0].transparent, None);
    assert_eq!(decoded.frames[0].left, 0);
    assert_eq!(decoded.frames[0].top, 0);
    assert_eq!(decoded.frames[0].width, w as u16);
    assert_eq!(decoded.frames[0].height, h as u16);
    assert_eq!(decoded.frames[0].dispose, DisposalMethod::Keep);

    // Later frames are cropped deltas that use the transparent index.
    for f in &decoded.frames[1..] {
        assert_eq!(f.transparent, Some(255));
        assert_eq!(f.dispose, DisposalMethod::Keep);
        assert!(
            usize::from(f.width) * usize::from(f.height) < w * h,
            "delta frame should be cropped"
        );
        assert!(f.buffer.contains(&255), "delta frame should contain transparent pixels");
    }

    // Decoded composites match the source at every frame.
    for (i, (src, composed)) in frames_rgb.iter().zip(decoded.canvas_rgb.iter()).enumerate() {
        assert_close(pixel(composed, w, 2, 2), bg, 6, &format!("frame {i} background"));
        assert_close(pixel(composed, w, 90 + 4, 40 + i * 2 + 4), blue, 6, &format!("frame {i} blue"));
        assert_close(pixel(composed, w, 8 + i * 4 + 4, 10 + 4), red, 6, &format!("frame {i} red"));
        // Pixel where the red square used to be must be restored to background.
        if i > 0 {
            let old_x = 8 + (i - 1) * 4;
            assert_close(
                pixel(composed, w, old_x, 12),
                bg,
                6,
                &format!("frame {i} vacated"),
            );
        }
    }

    // Delays track the 1/30s cadence: alternating 3 and 4 centiseconds.
    let total_delay: u32 = decoded.frames.iter().map(|f| u32::from(f.delay)).sum();
    // 7 intervals at 1/30s + one nominal final frame (~26 centiseconds).
    assert!(decoded.frames.iter().all(|f| (3..=4).contains(&f.delay)));
    assert!((25..=27).contains(&total_delay), "total delay {total_delay}");
}

#[test]
fn folds_identical_frames_into_previous_delay() {
    let w = 40usize;
    let h = 30usize;
    let mut recorder =
        GifRecorder::new(Vec::new(), GifConfig::new(w as u32, h as u32, 30, true).unwrap()).unwrap();

    let bg = solid_frame(w, h, [10, 20, 30]);
    // Five identical frames during 0.4s, then a change.
    for i in 0..5 {
        recorder.push_frame(&bg, i as f64 * 0.1).unwrap();
    }
    let mut changed = bg.clone();
    fill_rect(&mut changed, w, 5, 5, 10, 10, [250, 200, 0]);
    recorder.push_frame(&changed, 0.4).unwrap();

    let (bytes, stats) = recorder.finish().unwrap();
    assert_eq!(stats.input_frames, 6);
    assert_eq!(stats.emitted_frames, 2);

    let decoded = decode(&bytes);
    assert_eq!(decoded.frames.len(), 2);
    assert_eq!(decoded.frames[0].delay, 40, "static interval folded into 400 ms");
    assert_eq!(decoded.frames[1].delay, 3, "final frame gets nominal 1/30s delay");
    assert_close(pixel(&decoded.canvas_rgb[0], w, 10, 10), [10, 20, 30], 6, "bg");
    assert_close(pixel(&decoded.canvas_rgb[1], w, 10, 10), [250, 200, 0], 6, "changed square");
}

#[test]
fn single_frame_gif_is_valid() {
    let w = 17usize;
    let h = 9usize;
    let mut recorder =
        GifRecorder::new(Vec::new(), GifConfig::new(w as u32, h as u32, 20, false).unwrap()).unwrap();
    let frame = solid_frame(w, h, [12, 34, 56]);
    recorder.push_frame(&frame, 1.234).unwrap();
    let (bytes, stats) = recorder.finish().unwrap();
    assert_eq!(stats.emitted_frames, 1);
    assert!(bytes.starts_with(b"GIF89a"));
    let decoded = decode(&bytes);
    assert_eq!(decoded.frames.len(), 1);
    assert_eq!(decoded.frames[0].delay, 5, "1/20s == 5 centiseconds");
    assert_close(pixel(&decoded.canvas_rgb[0], w, 3, 3), [12, 34, 56], 6, "solid color");
}

#[test]
fn gradient_frames_keep_low_error_with_dithering() {
    let w = 128usize;
    let h = 96usize;
    let mut recorder =
        GifRecorder::new(Vec::new(), GifConfig::new(w as u32, h as u32, 24, true).unwrap()).unwrap();

    let mut src_frames = Vec::new();
    for f in 0..3usize {
        let mut frame = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let r = x * 255 / (w - 1);
                let g = y * 255 / (h - 1);
                let b = ((x + y + f * 20) % 256) as usize;
                frame.push(r as u8);
                frame.push(g as u8);
                frame.push(b as u8);
            }
        }
        recorder.push_frame(&frame, f as f64 / 24.0).unwrap();
        src_frames.push(frame);
    }
    let (bytes, _) = recorder.finish().unwrap();
    let decoded = decode(&bytes);
    assert_eq!(decoded.canvas_rgb.len(), 3);

    let mut total_abs = 0u64;
    let mut samples = 0u64;
    for (src, compose) in src_frames.iter().zip(decoded.canvas_rgb.iter()) {
        for (a, b) in src.iter().zip(compose.iter()) {
            total_abs += (i32::from(*a) - i32::from(*b)).unsigned_abs() as u64;
            samples += 1;
        }
    }
    let mean_abs = total_abs as f64 / samples as f64;
    assert!(mean_abs < 8.0, "mean absolute error too high: {mean_abs:.2}");
}

#[test]
fn resize_is_deterministic_for_tiny_and_wide_frames() {
    // 1x1 frame exercises edge handling in palette and LZW encoding.
    let mut rec =
        GifRecorder::new(Vec::new(), GifConfig::new(1, 1, 30, true).unwrap()).unwrap();
    rec.push_frame(&[9, 8, 7], 0.0).unwrap();
    let (bytes, _) = rec.finish().unwrap();
    let decoded = decode(&bytes);
    assert_eq!((decoded.width, decoded.height), (1, 1));
    assert_close(pixel(&decoded.canvas_rgb[0], 1, 0, 0), [9, 8, 7], 8, "1x1 pixel");

    // Wide 1-pixel-tall frame.
    let w = 300usize;
    let mut rec =
        GifRecorder::new(Vec::new(), GifConfig::new(w as u32, 1, 15, true).unwrap()).unwrap();
    let frame: Vec<u8> = (0..w).flat_map(|x| [(x % 256) as u8, 0, 255 - (x % 256) as u8]).collect();
    rec.push_frame(&frame, 0.0).unwrap();
    let (bytes, _) = rec.finish().unwrap();
    let decoded = decode(&bytes);
    assert_eq!((decoded.width, decoded.height), (w as u16, 1));
    assert_eq!(decoded.canvas_rgb[0].len(), w * 3);
}
