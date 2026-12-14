//! Aspect-fit pointer mapping, with top-left logical view coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Map closed content edges onto `[0, dimension - 1]`, flooring in between.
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
