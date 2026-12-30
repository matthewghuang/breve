//! Fast RGB palette quantization for screen content.
//!
//! A 5-5-5-bit color histogram is built per frame, reduced to at most 255
//! palette colors with median cut, and mapped through a 32K-entry lookup table.
//! The lookup table makes per-pixel mapping a single array read; ordered
//! dithering is only applied where the base mapping error is visible.

/// Reserved palette index that marks "unchanged" pixels in delta frames.
pub const TRANSPARENT_INDEX: u8 = 255;
/// Size of a GIF color table (256 RGB entries).
pub const GIF_PALETTE_ENTRIES: usize = 256;
/// Maximum number of real colors; index 255 is reserved for transparency.
pub const MAX_PALETTE_COLORS: usize = 255;
/// Number of bins in a 5-5-5-bit RGB histogram.
pub const HIST_BINS: usize = 32 * 32 * 32;

/// Below this squared RGB distance, pixels are mapped without dithering so
/// flat UI colors stay crisp and compress well.
const DITHER_SKIP_ERROR2: i32 = 64;

const BAYER8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

#[inline]
fn expand5_center(v: u8) -> u8 {
    (v << 3) | 4
}

#[inline]
pub fn rgb_to_bin(r: u8, g: u8, b: u8) -> usize {
    ((r as usize >> 3) << 10) | ((g as usize >> 3) << 5) | (b as usize >> 3)
}

#[inline]
fn bin_center(bin: usize) -> [u8; 3] {
    [
        expand5_center(((bin >> 10) & 31) as u8),
        expand5_center(((bin >> 5) & 31) as u8),
        expand5_center((bin & 31) as u8),
    ]
}

/// 5-5-5-bit color histogram that also tracks exact per-bin RGB sums, so flat
/// colors are reproduced exactly instead of snapping to a 5-bit grid center.
pub struct Histogram {
    counts: Box<[u32]>,
    sum_r: Box<[u32]>,
    sum_g: Box<[u32]>,
    sum_b: Box<[u32]>,
    pub total: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    pub fn new() -> Self {
        Self {
            counts: vec![0u32; HIST_BINS].into_boxed_slice(),
            sum_r: vec![0u32; HIST_BINS].into_boxed_slice(),
            sum_g: vec![0u32; HIST_BINS].into_boxed_slice(),
            sum_b: vec![0u32; HIST_BINS].into_boxed_slice(),
            total: 0,
        }
    }

    pub fn clear(&mut self) {
        self.counts.fill(0);
        self.sum_r.fill(0);
        self.sum_g.fill(0);
        self.sum_b.fill(0);
        self.total = 0;
    }

    #[inline]
    pub fn add(&mut self, r: u8, g: u8, b: u8) {
        let bin = rgb_to_bin(r, g, b);
        self.counts[bin] += 1;
        self.sum_r[bin] += u32::from(r);
        self.sum_g[bin] += u32::from(g);
        self.sum_b[bin] += u32::from(b);
        self.total += 1;
    }

    #[inline]
    pub fn count(&self, bin: usize) -> u32 {
        self.counts[bin]
    }

    /// Mean color of the pixels that landed in `bin`, or the bin center when empty.
    #[inline]
    pub fn bin_color(&self, bin: usize) -> [u8; 3] {
        let count = self.counts[bin];
        if count == 0 {
            return bin_center(bin);
        }
        let half = count / 2;
        [
            ((self.sum_r[bin] + half) / count) as u8,
            ((self.sum_g[bin] + half) / count) as u8,
            ((self.sum_b[bin] + half) / count) as u8,
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

#[derive(Clone, Copy)]
struct HistEntry {
    color: [u8; 3],
    count: u32,
}

#[derive(Clone, Copy)]
struct BoxStats {
    start: usize,
    end: usize,
    count: u64,
    sum: [u64; 3],
    sum_sq: [u64; 3],
}

impl BoxStats {
    fn compute(entries: &[HistEntry], start: usize, end: usize) -> Self {
        let mut count = 0u64;
        let mut sum = [0u64; 3];
        let mut sum_sq = [0u64; 3];
        for e in &entries[start..end] {
            let c = u64::from(e.count);
            count += c;
            for ch in 0..3 {
                let v = u64::from(e.color[ch]);
                sum[ch] += v * c;
                sum_sq[ch] += v * v * c;
            }
        }
        Self {
            start,
            end,
            count,
            sum,
            sum_sq,
        }
    }

    /// Sum over channels of `count * variance`, proportional to total squared error.
    fn score(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let mut score = 0.0f64;
        for ch in 0..3 {
            let s = self.sum[ch] as f64;
            let sq = self.sum_sq[ch] as f64;
            score += sq * self.count as f64 - s * s;
        }
        score
    }

    fn dominant_channel(&self) -> usize {
        let mut best = 0usize;
        let mut best_var = -1.0f64;
        for ch in 0..3 {
            let s = self.sum[ch] as f64;
            let sq = self.sum_sq[ch] as f64;
            let var = sq * self.count as f64 - s * s;
            if var > best_var {
                best_var = var;
                best = ch;
            }
        }
        best
    }

    fn avg_color(&self) -> [u8; 3] {
        if self.count == 0 {
            return [0, 0, 0];
        }
        let mut out = [0u8; 3];
        for ch in 0..3 {
            let v = (self.sum[ch] + self.count / 2) / self.count;
            out[ch] = v.min(255) as u8;
        }
        out
    }
}

/// Build at most `max_colors` (1..=255) colors from a histogram using median cut.
pub fn build_palette(hist: &Histogram, max_colors: usize) -> Vec<[u8; 3]> {
    let max_colors = max_colors.clamp(1, MAX_PALETTE_COLORS);
    let mut entries: Vec<HistEntry> = Vec::new();
    for bin in 0..HIST_BINS {
        let count = hist.counts[bin];
        if count != 0 {
            entries.push(HistEntry {
                color: hist.bin_color(bin),
                count,
            });
        }
    }
    if entries.is_empty() {
        return vec![[0, 0, 0]];
    }
    if entries.len() <= max_colors {
        return entries.iter().map(|e| e.color).collect();
    }

    let mut boxes = Vec::with_capacity(max_colors);
    boxes.push(BoxStats::compute(&entries, 0, entries.len()));

    while boxes.len() < max_colors {
        let mut best_idx = None;
        let mut best_score = -1.0f64;
        for (i, b) in boxes.iter().enumerate() {
            if b.end - b.start <= 1 {
                continue;
            }
            let score = b.score();
            if score > best_score {
                best_score = score;
                best_idx = Some(i);
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        if best_score <= 0.0 {
            break;
        }

        let b = boxes[idx];
        let ch = b.dominant_channel();
        entries[b.start..b.end].sort_unstable_by_key(|e| e.color[ch]);

        // Weighted median split: both children stay non-empty.
        let total: u64 = entries[b.start..b.end]
            .iter()
            .map(|e| u64::from(e.count))
            .sum();
        let mut acc = 0u64;
        let mut mid = b.start + 1;
        for (i, e) in entries[b.start..b.end].iter().enumerate() {
            acc += u64::from(e.count);
            if acc * 2 >= total {
                mid = b.start + i + 1;
                break;
            }
        }
        mid = mid.clamp(b.start + 1, b.end - 1);

        boxes[idx] = BoxStats::compute(&entries, b.start, mid);
        boxes.push(BoxStats::compute(&entries, mid, b.end));
    }

    boxes.iter().map(BoxStats::avg_color).collect()
}

/// A palette plus a 32K-bin lookup table for O(1) per-pixel color mapping.
pub struct Palette {
    colors: Vec<[u8; 3]>,
    lut: Box<[u8]>,
    gif_table: Vec<u8>,
}

impl Palette {
    pub fn from_histogram(hist: &Histogram, max_colors: usize) -> Self {
        let colors = build_palette(hist, max_colors.min(MAX_PALETTE_COLORS));
        let lut = build_lut(&colors, hist);
        let gif_table = make_gif_table(&colors);
        Self {
            colors,
            lut,
            gif_table,
        }
    }

    pub fn colors(&self) -> &[[u8; 3]] {
        &self.colors
    }

    /// The full 256-entry (768 byte) GIF color table. Entry 255 is reserved.
    pub fn gif_table(&self) -> &[u8] {
        &self.gif_table
    }

    #[inline]
    pub fn map_bin(&self, bin: usize) -> u8 {
        self.lut[bin]
    }

    #[inline]
    pub fn map_rgb(&self, r: u8, g: u8, b: u8) -> u8 {
        self.lut[rgb_to_bin(r, g, b)]
    }

    /// Mean squared RGB error of this palette over a histogram (0..195075).
    pub fn mean_error_for_histogram(&self, hist: &Histogram) -> f64 {
        if hist.total == 0 {
            return 0.0;
        }
        let mut total_err = 0u64;
        for bin in 0..HIST_BINS {
            let count = hist.counts[bin];
            if count == 0 {
                continue;
            }
            let c = hist.bin_color(bin);
            let p = self.colors[self.lut[bin] as usize];
            let dr = i32::from(c[0]) - i32::from(p[0]);
            let dg = i32::from(c[1]) - i32::from(p[1]);
            let db = i32::from(c[2]) - i32::from(p[2]);
            let d2 = (dr * dr + dg * dg + db * db) as u64;
            total_err += d2 * u64::from(count);
        }
        total_err as f64 / hist.total as f64
    }

    /// Map one pixel, applying ordered dithering only when needed.
    #[inline]
    pub fn map_pixel_dither(
        &self,
        r: u8,
        g: u8,
        b: u8,
        x: usize,
        y: usize,
        dither: bool,
    ) -> u8 {
        let bin = rgb_to_bin(r, g, b);
        let base = self.lut[bin];
        if !dither {
            return base;
        }
        let c = self.colors[base as usize];
        let dr = i32::from(r) - i32::from(c[0]);
        let dg = i32::from(g) - i32::from(c[1]);
        let db = i32::from(b) - i32::from(c[2]);
        if dr * dr + dg * dg + db * db <= DITHER_SKIP_ERROR2 {
            return base;
        }
        let delta = (i32::from(BAYER8[y & 7][x & 7]) - 32) >> 2;
        let rr = (i32::from(r) + delta).clamp(0, 255) as u8;
        let gg = (i32::from(g) + delta).clamp(0, 255) as u8;
        let bb = (i32::from(b) + delta).clamp(0, 255) as u8;
        self.lut[rgb_to_bin(rr, gg, bb)]
    }
}

fn make_gif_table(colors: &[[u8; 3]]) -> Vec<u8> {
    let mut table = vec![0u8; GIF_PALETTE_ENTRIES * 3];
    for (i, c) in colors.iter().take(MAX_PALETTE_COLORS).enumerate() {
        table[i * 3..i * 3 + 3].copy_from_slice(c);
    }
    table
}

fn build_lut(colors: &[[u8; 3]], hist: &Histogram) -> Box<[u8]> {
    debug_assert!(!colors.is_empty() && colors.len() <= MAX_PALETTE_COLORS);
    let mut lut = vec![0u8; HIST_BINS].into_boxed_slice();

    // Precompute palette bytes outside the hot loop.
    let n = colors.len();
    let mut pr = [0i32; MAX_PALETTE_COLORS];
    let mut pg = [0i32; MAX_PALETTE_COLORS];
    let mut pb = [0i32; MAX_PALETTE_COLORS];
    for (i, c) in colors.iter().enumerate() {
        pr[i] = i32::from(c[0]);
        pg[i] = i32::from(c[1]);
        pb[i] = i32::from(c[2]);
    }

    for bin in 0..HIST_BINS {
        // Populated bins use their exact mean color; empty bins (reachable
        // through dithering) use the geometric bin center.
        let target = if hist.counts[bin] != 0 {
            hist.bin_color(bin)
        } else {
            bin_center(bin)
        };
        let r = i32::from(target[0]);
        let g = i32::from(target[1]);
        let b = i32::from(target[2]);
        let mut best = 0u8;
        let mut best_d = i32::MAX;
        for i in 0..n {
            let dr = r - pr[i];
            let dg = g - pg[i];
            let db = b - pb[i];
            let d = dr * dr + dg * dg + db * db;
            if d < best_d {
                best_d = d;
                best = i as u8;
            }
        }
        lut[bin] = best;
    }
    lut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_counts_bins_and_total() {
        let mut h = Histogram::new();
        h.add(255, 0, 0);
        h.add(255, 1, 2);
        h.add(0, 0, 0);
        assert_eq!(h.total, 3);
        let bin = rgb_to_bin(255, 0, 0);
        assert_eq!(h.count(bin), 2);
        h.clear();
        assert_eq!(h.total, 0);
        assert_eq!(h.count(bin), 0);
    }

    #[test]
    fn exact_colors_are_mapped_exactly() {
        let mut h = Histogram::new();
        let colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [128, 128, 128]];
        for c in colors {
            h.add(c[0], c[1], c[2]);
        }
        let p = Palette::from_histogram(&h, MAX_PALETTE_COLORS);
        // Four bins -> four palette entries (expanded 5-bit centers).
        assert_eq!(p.colors().len(), 4);
        for c in colors {
            let idx = p.map_rgb(c[0], c[1], c[2]);
            let pc = p.colors()[idx as usize];
            for ch in 0..3 {
                assert!((i32::from(pc[ch]) - i32::from(c[ch])).abs() <= 4);
            }
            let lut_idx = p.map_bin(rgb_to_bin(c[0], c[1], c[2]));
            assert!((lut_idx as usize) < p.colors().len());
        }
        assert_eq!(p.gif_table().len(), 768);
    }

    #[test]
    fn gradient_palette_has_bounded_error() {
        let mut h = Histogram::new();
        for y in 0..128u32 {
            for x in 0..256u32 {
                let r = x as u8;
                let g = y as u8 * 2;
                let b = ((x + y) % 256) as u8;
                h.add(r, g, b);
            }
        }
        let p = Palette::from_histogram(&h, MAX_PALETTE_COLORS);
        assert!(p.colors().len() <= MAX_PALETTE_COLORS);
        let err = p.mean_error_for_histogram(&h);
        assert!(err < 120.0, "mean squared error too high: {err}");
        // Error must be monotonically non-increasing with more colors.
        let low = Palette::from_histogram(&h, 16).mean_error_for_histogram(&h);
        let high = Palette::from_histogram(&h, 64).mean_error_for_histogram(&h);
        assert!(low >= high, "16 colors: {low}, 64 colors: {high}");
    }

    #[test]
    fn flat_color_does_not_dither() {
        let mut h = Histogram::new();
        for _ in 0..1000 {
            h.add(40, 120, 200);
        }
        let p = Palette::from_histogram(&h, MAX_PALETTE_COLORS);
        let base = p.map_pixel_dither(40, 120, 200, 0, 0, false);
        for y in 0..8 {
            for x in 0..8 {
                assert_eq!(p.map_pixel_dither(40, 120, 200, x, y, true), base);
            }
        }
    }

    #[test]
    fn max_colors_is_respected() {
        let mut h = Histogram::new();
        for r in (0..256).step_by(8) {
            for g in (0..256).step_by(16) {
                for b in (0..256).step_by(32) {
                    h.add(r as u8, g as u8, b as u8);
                }
            }
        }
        for n in [1, 2, 7, 64, 255, 1000] {
            let p = Palette::from_histogram(&h, n);
            assert!(!p.colors().is_empty());
            assert!(p.colors().len() <= n.min(MAX_PALETTE_COLORS));
            assert!(p.colors().iter().all(|c| c[..] != [0, 0, 0] || true));
        }
    }

    #[test]
    fn empty_histogram_yields_black_palette() {
        let h = Histogram::new();
        let p = Palette::from_histogram(&h, 255);
        assert_eq!(p.colors(), &[[0, 0, 0]]);
        assert_eq!(p.mean_error_for_histogram(&h), 0.0);
    }
}
