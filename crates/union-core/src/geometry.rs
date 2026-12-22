//! Screen placement and aspect-fit pointer mapping.
// Matches the macOS placement bridge's four doubles.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScreenHalf {
    Left,
    #[default]
    Right,
}

impl ScreenHalf {
    /// Return the outer frame for this half of the usable screen in the same
    /// logical coordinates, or `None` for invalid or collapsed geometry.
    pub fn frame(self, visible: Rect) -> Option<Rect> {
        if ![visible.x, visible.y, visible.w, visible.h]
            .iter()
            .all(|v| v.is_finite())
            || visible.w <= 0.0
            || visible.h <= 0.0
        {
            return None;
        }
        let right = visible.x + visible.w;
        let top = visible.y + visible.h;
        let half_width = visible.w / 2.0;
        let split = visible.x + half_width;
        if !right.is_finite()
            || !top.is_finite()
            || top <= visible.y
            || split <= visible.x
            || split >= right
        {
            return None;
        }

        let (x, w, end) = match self {
            // Reuse the split's exact addend. Subtracting the origin from
            // the rounded split could move the reconstructed edge inward.
            Self::Left => (visible.x, half_width, split),
            // Measure back from the right edge to avoid exceeding it.
            Self::Right => (split, right - split, right),
        };
        let frame_right = x + w;
        if frame_right <= x || frame_right > end {
            return None;
        }
        Some(Rect { x, w, ..visible })
    }
}

/// Return an outer frame covering the right half of the usable screen.
pub fn right_half(visible: Rect) -> Option<Rect> {
    ScreenHalf::Right.frame(visible)
}

/// Map closed content edges in top-left logical view coordinates onto
/// `[0, dimension - 1]`, flooring in between.
/// Reject unrepresentable/degenerate geometry rather than saturating a cast.
pub fn map_pointer(
    view: Rect,
    pixels: (u32, u32),
    origin: (i32, i32),
    point: (f64, f64),
) -> Option<(i32, i32)> {
    if ![view.x, view.y, view.w, view.h, point.0, point.1]
        .iter()
        .all(|v| v.is_finite())
        || view.w <= 0.0
        || view.h <= 0.0
        || pixels.0 == 0
        || pixels.1 == 0
        || pixels.0 > 32768
        || pixels.1 > 32768
    {
        return None;
    }
    origin.0.checked_add((pixels.0 - 1) as i32)?;
    origin.1.checked_add((pixels.1 - 1) as i32)?;
    let view_right = view.x + view.w;
    let view_bottom = view.y + view.h;
    if !view_right.is_finite()
        || !view_bottom.is_finite()
        || view_right <= view.x
        || view_bottom <= view.y
    {
        return None;
    }
    if point.0 < view.x || point.0 > view_right || point.1 < view.y || point.1 > view_bottom {
        return None;
    }
    let scale_x = view.w / f64::from(pixels.0);
    let scale_y = view.h / f64::from(pixels.1);
    let scale = scale_x.min(scale_y);
    // Keep the limiting axis exactly on its view edges: divide-then-multiply
    // rounding can otherwise create a microscopic letterbox or out-of-view hit.
    let (w, h) = if scale_x <= scale_y {
        (view.w, f64::from(pixels.1) * scale)
    } else {
        (f64::from(pixels.0) * scale, view.h)
    };
    if !scale.is_finite()
        || scale <= 0.0
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return None;
    }
    // Validate raw products before clamping rounding overshoot: min() would
    // otherwise conceal an infinite intermediate at extreme finite sizes.
    let (w, h) = (w.min(view.w), h.min(view.h));
    let left = view.x + (view.w - w) / 2.0;
    let top = view.y + (view.h - h) / 2.0;
    let right = left + w;
    let bottom = top + h;
    if ![left, top, right, bottom].iter().all(|v| v.is_finite())
        || right <= left
        || bottom <= top
        || point.0 < left
        || point.0 > right
        || point.1 < top
        || point.1 > bottom
    {
        return None;
    }
    fn axis(point: f64, start: f64, end: f64, extent: f64, pixels: u32) -> Option<i32> {
        let fraction = if point == end {
            1.0
        } else {
            (point - start) / extent
        };
        if !fraction.is_finite() {
            return None;
        }
        Some((fraction.clamp(0.0, 1.0) * f64::from(pixels - 1)).floor() as i32)
    }
    Some((
        origin
            .0
            .checked_add(axis(point.0, left, right, w, pixels.0)?)?,
        origin
            .1
            .checked_add(axis(point.1, top, bottom, h, pixels.1)?)?,
    ))
}

/// Signed physical-pixel bounds: `[left, right)` × `[top, bottom)`.
/// The exclusive edges must be representable without wrapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Two normalized axes in the range `0..=65535`, not an input permit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalizedPointer {
    pub x: u16,
    pub y: u16,
}

/// Normalize a signed physical-pixel point on the captured monitor relative
/// to the virtual desktop. Both rectangles must come from trusted host
/// geometry in the same current physical-pixel space. Reject invalid bounds,
/// an uncontained capture, and off-monitor points rather than clamping.
///
/// Use a portable bin model: `floor(normalized * extent / 65536)` gives the
/// pixel's offset from the desktop origin. An axis must have 1–65536 pixels.
/// The first and last pixels map to 0 and 65535, respectively, except that a
/// singleton axis maps to 0. Interior pixels use the lowest value in their
/// bin. This is not a documented Windows interior inverse or DPI guarantee.
pub fn normalize_host_pointer(
    captured: PixelBounds,
    desktop: PixelBounds,
    point: (i32, i32),
) -> Option<NormalizedPointer> {
    let (x, y) = point;
    // Membership also rejects empty or reversed capture axes.
    if captured.left < desktop.left
        || captured.right > desktop.right
        || captured.top < desktop.top
        || captured.bottom > desktop.bottom
        || !(captured.left..captured.right).contains(&x)
        || !(captured.top..captured.bottom).contains(&y)
    {
        return None;
    }
    Some(NormalizedPointer {
        x: normalize_axis(x, desktop.left, desktop.right)?,
        y: normalize_axis(y, desktop.top, desktop.bottom)?,
    })
}

fn normalize_axis(point: i32, start: i32, end: i32) -> Option<u16> {
    const LEVELS: u64 = 1 << u16::BITS;
    let extent = u64::try_from(i64::from(end) - i64::from(start)).ok()?;
    if !(1..=LEVELS).contains(&extent) {
        return None;
    }
    // Point membership and containment prove offset < extent.
    let offset = u64::try_from(i64::from(point) - i64::from(start)).ok()?;
    if offset == 0 {
        return Some(0);
    }
    if offset == extent - 1 {
        return Some(u16::MAX);
    }
    // The bin [offset * LEVELS / extent, (offset + 1) * LEVELS / extent)
    // has length at least one, so rounding its lower edge up stays inside.
    u16::try_from((offset * LEVELS).div_ceil(extent)).ok()
}
