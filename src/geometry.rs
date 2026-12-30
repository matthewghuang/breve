//! Pure geometry helpers shared by the selection overlay, the CLI and tests.
//!
//! Coordinate systems used here:
//! - *Cocoa*: global points, origin at the bottom-left of the primary display, y up.
//! - *Quartz*: global points, origin at the top-left of the primary display, y down.
//! - *Display-local*: points relative to a display's top-left corner, y down.
//!   `SCStreamConfiguration.sourceRect` uses display-local points.

/// Rectangle in floating point points. Matches the layout of `CGRect`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl RectF {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn max_x(self) -> f64 {
        self.x + self.width
    }

    pub fn max_y(self) -> f64 {
        self.y + self.height
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
    }

    /// Intersection with `other`. Returns a zero-sized rect when disjoint.
    pub fn intersect(self, other: RectF) -> RectF {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.max_x().min(other.max_x());
        let y1 = self.max_y().min(other.max_y());
        RectF::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }

    /// Clamp this rect so that it lies inside `bounds` (which starts at 0,0).
    pub fn clamp_to_origin_box(self, width: f64, height: f64) -> RectF {
        let x = self.x.max(0.0).min(width);
        let y = self.y.max(0.0).min(height);
        let w = self.width.max(0.0).min(width - x);
        let h = self.height.max(0.0).min(height - y);
        RectF::new(x, y, w, h)
    }
}

/// Information about a physical display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// Bounds in global Quartz points (top-left origin).
    pub bounds: RectF,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub is_main: bool,
}

impl DisplayInfo {
    /// Points-to-pixels scale factors for this display.
    pub fn pixel_scale(&self) -> (f64, f64) {
        let sx = if self.bounds.width > 0.0 {
            f64::from(self.pixel_width) / self.bounds.width
        } else {
            1.0
        };
        let sy = if self.bounds.height > 0.0 {
            f64::from(self.pixel_height) / self.bounds.height
        } else {
            1.0
        };
        (sx, sy)
    }
}

/// A confirmed capture target: a display and a region in display-local points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Selection {
    pub display_id: u32,
    pub rect: RectF,
}

/// Build a normalized rect from two dragged corners.
pub fn normalize_rect(x0: f64, y0: f64, x1: f64, y1: f64) -> RectF {
    RectF::new(
        x0.min(x1),
        y0.min(y1),
        (x1 - x0).abs(),
        (y1 - y0).abs(),
    )
}

/// Convert a Cocoa global rect (bottom-left origin) to Quartz global (top-left).
///
/// `primary_height` is the height of the primary display in points.
pub fn cocoa_to_quartz_rect(cocoa: RectF, primary_height: f64) -> RectF {
    RectF::new(
        cocoa.x,
        primary_height - (cocoa.y + cocoa.height),
        cocoa.width,
        cocoa.height,
    )
}

/// Inverse of [`cocoa_to_quartz_rect`].
pub fn quartz_to_cocoa_rect(quartz: RectF, primary_height: f64) -> RectF {
    RectF::new(
        quartz.x,
        primary_height - (quartz.y + quartz.height),
        quartz.width,
        quartz.height,
    )
}

/// Validate and clamp a display-local region against the display's point size.
///
/// The region must start inside the display. Parts extending past the right or
/// bottom edge are clamped away. Returns `None` for empty or non-finite regions.
pub fn validate_local_region(rect: RectF, display_width: f64, display_height: f64) -> Option<RectF> {
    if !rect.is_finite() || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    if rect.x < 0.0 || rect.y < 0.0 || rect.x >= display_width || rect.y >= display_height {
        return None;
    }
    let clamped = rect.clamp_to_origin_box(display_width, display_height);
    if clamped.width < 1.0 || clamped.height < 1.0 {
        return None;
    }
    Some(clamped)
}

/// Convert a Cocoa global drag rect on `display` into a [`Selection`].
///
/// The rect is intersected with the display's Quartz bounds. Returns `None`
/// when the intersection is smaller than one point in either dimension.
pub fn selection_from_cocoa_global(
    display: &DisplayInfo,
    cocoa_rect: RectF,
    primary_height: f64,
) -> Option<Selection> {
    let quartz = cocoa_to_quartz_rect(cocoa_rect, primary_height);
    let intersect = quartz.intersect(display.bounds);
    if intersect.width < 1.0 || intersect.height < 1.0 {
        return None;
    }
    let local = RectF::new(
        intersect.x - display.bounds.x,
        intersect.y - display.bounds.y,
        intersect.width,
        intersect.height,
    );
    let local = validate_local_region(local, display.bounds.width, display.bounds.height)?;
    Some(Selection {
        display_id: display.id,
        rect: local,
    })
}

pub fn full_display_selection(display: &DisplayInfo) -> Selection {
    Selection {
        display_id: display.id,
        rect: RectF::new(0.0, 0.0, display.bounds.width, display.bounds.height),
    }
}

/// Pixel size of a display-local point region.
pub fn region_pixel_size(display: &DisplayInfo, rect: RectF) -> (u32, u32) {
    let (sx, sy) = display.pixel_scale();
    let pw = (rect.width * sx).round().max(1.0);
    let ph = (rect.height * sy).round().max(1.0);
    (pw as u32, ph as u32)
}

/// Downscale output pixel dimensions so the width does not exceed `max_width`.
///
/// `max_width = None` or `Some(0)` keeps native pixel size. Aspect ratio is
/// preserved with rounding. Output is clamped to GIF's 16-bit dimension limit.
pub fn scaled_output_size(pixel_width: u32, pixel_height: u32, max_width: Option<u32>) -> (u32, u32) {
    let pw = pixel_width.max(1);
    let ph = pixel_height.max(1);
    let (mut w, mut h) = match max_width {
        Some(m) if m > 0 && pw > m => {
            let scaled_h = ((f64::from(ph) * f64::from(m)) / f64::from(pw)).round();
            (m, (scaled_h as u32).max(1))
        }
        _ => (pw, ph),
    };
    w = w.min(65535);
    h = h.min(65535);
    (w, h)
}

/// Parse a `x,y,w,h` region string in display-local points.
pub fn parse_region(input: &str) -> Result<RectF, String> {
    let parts: Vec<&str> = input.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(format!(
            "invalid region '{input}': expected x,y,w,h (for example 0,0,800,600)"
        ));
    }
    let mut values = [0.0f64; 4];
    for (slot, part) in values.iter_mut().zip(parts) {
        *slot = part
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{part}' in region '{input}'"))?;
    }
    let rect = RectF::new(values[0], values[1], values[2], values[3]);
    if !rect.is_finite() || rect.width <= 0.0 || rect.height <= 0.0 {
        return Err(format!(
            "invalid region '{input}': x, y must be finite and width, height must be positive"
        ));
    }
    Ok(rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u32, bounds: RectF, pw: u32, ph: u32) -> DisplayInfo {
        DisplayInfo {
            id,
            bounds,
            pixel_width: pw,
            pixel_height: ph,
            is_main: id == 1,
        }
    }

    #[test]
    fn cocoa_quartz_roundtrip_to_primary_display() {
        let cocoa = RectF::new(100.0, 100.0, 200.0, 150.0);
        let quartz = cocoa_to_quartz_rect(cocoa, 900.0);
        assert_eq!(quartz, RectF::new(100.0, 650.0, 200.0, 150.0));
        assert_eq!(quartz_to_cocoa_rect(quartz, 900.0), cocoa);
    }

    #[test]
    fn cocoa_quartz_secondary_display_above_primary() {
        // Display above the primary: Quartz y is negative, Cocoa y > primary height.
        let cocoa = RectF::new(0.0, 900.0, 1440.0, 900.0);
        let quartz = cocoa_to_quartz_rect(cocoa, 900.0);
        assert_eq!(quartz, RectF::new(0.0, -900.0, 1440.0, 900.0));
    }

    #[test]
    fn selection_is_relative_to_display_origin() {
        let d = display(7, RectF::new(-1440.0, 0.0, 1440.0, 900.0), 2880, 1800);
        // A 100x100 pt rect at top-left of the secondary display.
        let cocoa = RectF::new(-1440.0, 800.0, 100.0, 100.0);
        let sel = selection_from_cocoa_global(&d, cocoa, 900.0).unwrap();
        assert_eq!(sel.display_id, 7);
        assert_eq!(sel.rect, RectF::new(0.0, 0.0, 100.0, 100.0));
    }

    #[test]
    fn selection_is_clamped_to_display() {
        let d = display(1, RectF::new(0.0, 0.0, 1000.0, 800.0), 2000, 1600);
        // Cocoa y=0 is bottom of screen; drag extends past right edge.
        let cocoa = RectF::new(900.0, 50.0, 300.0, 100.0);
        let sel = selection_from_cocoa_global(&d, cocoa, 800.0).unwrap();
        assert_eq!(sel.rect.width, 100.0);
        assert_eq!(sel.rect.x, 900.0);
        // Quartz y = 800 - 150 = 650.
        assert_eq!(sel.rect.y, 650.0);
        assert_eq!(sel.rect.height, 100.0);
    }

    #[test]
    fn selection_outside_display_is_rejected() {
        let d = display(1, RectF::new(0.0, 0.0, 1000.0, 800.0), 1000, 800);
        let cocoa = RectF::new(1200.0, 100.0, 50.0, 50.0);
        assert!(selection_from_cocoa_global(&d, cocoa, 800.0).is_none());
    }

    #[test]
    fn region_pixel_size_scales_for_retina() {
        let d = display(1, RectF::new(0.0, 0.0, 1440.0, 900.0), 2880, 1800);
        assert_eq!(d.pixel_scale(), (2.0, 2.0));
        assert_eq!(region_pixel_size(&d, RectF::new(10.0, 20.0, 400.0, 300.0)), (800, 600));
    }

    #[test]
    fn output_size_preserves_aspect_and_caps_width() {
        assert_eq!(scaled_output_size(2880, 1800, Some(800)), (800, 500));
        assert_eq!(scaled_output_size(1440, 900, Some(800)), (800, 500));
        assert_eq!(scaled_output_size(700, 500, Some(800)), (700, 500));
        assert_eq!(scaled_output_size(2880, 1800, None), (2880, 1800));
        assert_eq!(scaled_output_size(2880, 1800, Some(0)), (2880, 1800));
        // Extremely wide regions never collapse to zero height.
        assert_eq!(scaled_output_size(4000, 1, Some(100)), (100, 1));
    }

    #[test]
    fn parse_region_accepts_spaces_and_rejects_bad_input() {
        assert_eq!(
            parse_region("10, 20, 300, 200"),
            Ok(RectF::new(10.0, 20.0, 300.0, 200.0))
        );
        assert!(parse_region("10,20,300").is_err());
        assert!(parse_region("a,b,c,d").is_err());
        assert!(parse_region("10,20,0,100").is_err());
        assert!(parse_region("10,20,-5,100").is_err());
        assert!(parse_region("10,20,NaN,100").is_err());
    }

    #[test]
    fn normalize_rect_handles_dragging_up_and_left() {
        assert_eq!(normalize_rect(300.0, 400.0, 100.0, 150.0), RectF::new(100.0, 150.0, 200.0, 250.0));
    }
}
