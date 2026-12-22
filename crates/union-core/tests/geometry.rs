use union_core::geometry::{
    NormalizedPointer, PixelBounds, Rect, ScreenHalf, map_pointer, normalize_host_pointer,
    right_half,
};

#[test]
fn right_half_uses_visible_frame() {
    let visible = rect(0.0, 0.0, 1500.0, 900.0);
    assert_eq!(right_half(visible), Some(rect(750.0, 0.0, 750.0, 900.0)));
}

#[test]
fn left_half_uses_visible_frame_and_shares_the_right_half_split() {
    for (visible, expected) in [
        (
            rect(2050.0, 44.0, 1451.0, 850.0),
            rect(2050.0, 44.0, 725.5, 850.0),
        ),
        (
            rect(-1950.0, -900.0, 1512.0, 850.0),
            rect(-1950.0, -900.0, 756.0, 850.0),
        ),
    ] {
        let left = ScreenHalf::Left.frame(visible).unwrap();
        let right = ScreenHalf::Right.frame(visible).unwrap();
        assert_eq!(left, expected);
        assert_eq!(left.x + left.w, right.x);
    }
}

#[test]
fn left_half_shares_the_right_half_split_at_a_fractional_negative_origin() {
    let visible = rect(-56.00000000000006, 44.0, 1136.0000000000002, 850.0);
    let left = ScreenHalf::Left.frame(visible).unwrap();
    let right = ScreenHalf::Right.frame(visible).unwrap();
    assert_eq!(left.x + left.w, right.x);
}

#[test]
fn left_half_rejects_an_invalid_or_collapsed_visible_frame() {
    for visible in [
        rect(f64::NAN, 0.0, 100.0, 100.0),
        rect(0.0, 0.0, -1.0, 100.0),
        rect(1.0, 0.0, f64::EPSILON, 100.0),
        rect(0.0, f64::MAX, 100.0, f64::MAX),
    ] {
        assert_eq!(ScreenHalf::Left.frame(visible), None);
    }
}

#[test]
fn right_half_preserves_positive_and_negative_display_origins() {
    for (visible, expected) in [
        (
            rect(2050.0, 44.0, 1451.0, 850.0),
            rect(2775.5, 44.0, 725.5, 850.0),
        ),
        (
            rect(-1950.0, -900.0, 1512.0, 850.0),
            rect(-1194.0, -900.0, 756.0, 850.0),
        ),
    ] {
        assert_eq!(right_half(visible), Some(expected));
    }
}

#[test]
fn right_half_stays_within_usable_edges_without_rounding_outward() {
    // Adding the half width to this midpoint would round past the right edge.
    let visible = rect(-3.9, 57.25, 1.7, 791.5);
    let frame = right_half(visible).unwrap();
    assert_eq!(frame.x, visible.x + visible.w / 2.0);
    assert_eq!(frame.x + frame.w, visible.x + visible.w);
    assert_eq!(frame.y, visible.y);
    assert_eq!(frame.y + frame.h, visible.y + visible.h);
}

#[test]
fn right_half_rejects_invalid_coordinates_and_dimensions() {
    for visible in [
        rect(f64::NAN, 0.0, 400.0, 300.0),
        rect(0.0, f64::NEG_INFINITY, 400.0, 300.0),
        rect(0.0, 0.0, f64::INFINITY, 300.0),
        rect(0.0, 0.0, 400.0, f64::NAN),
        rect(0.0, 0.0, 0.0, 300.0),
        rect(0.0, 0.0, -400.0, 300.0),
        rect(0.0, 0.0, 400.0, 0.0),
        rect(0.0, 0.0, 400.0, -300.0),
        rect(f64::MAX, 0.0, f64::MAX, 300.0),
        rect(0.0, f64::MAX, 400.0, f64::MAX),
    ] {
        assert_eq!(right_half(visible), None, "{visible:?}");
    }
}

#[test]
fn right_half_rejects_geometry_that_collapses_at_its_origin() {
    for visible in [
        rect(0.0, 0.0, f64::from_bits(1), 300.0),
        rect(1.0, 0.0, f64::EPSILON, 300.0),
        rect(1.0, 0.0, f64::EPSILON / 2.0, 300.0),
        rect(0.0, 1.0, 400.0, f64::EPSILON / 2.0),
    ] {
        assert_eq!(right_half(visible), None, "{visible:?}");
    }
}

#[test]
fn overflowing_content_product_is_not_hidden_by_clamping() {
    let v = rect(0.0, 0.0, f64::MAX, f64::MAX);
    assert_eq!(map_pointer(v, (3, 3), (0, 0), (0.0, 0.0)), None);
}

#[test]
fn aspect_fit_limiting_axis_stays_on_view_edges() {
    let v = rect(0.0, 0.0, 1000.0, 1000.0);
    for width in 1..=32768 {
        assert_eq!(
            map_pointer(v, (width, 1), (0, 0), (0.0, 500.0)),
            Some((0, 0)),
            "left width={width}"
        );
        assert_eq!(
            map_pointer(v, (width, 1), (0, 0), (1000.0, 500.0)),
            Some((width as i32 - 1, 0)),
            "right width={width}"
        );
        assert_eq!(
            map_pointer(v, (1, width), (0, 0), (500.0, 0.0)),
            Some((0, 0)),
            "top height={width}"
        );
        assert_eq!(
            map_pointer(v, (1, width), (0, 0), (500.0, 1000.0)),
            Some((0, width as i32 - 1)),
            "bottom height={width}"
        );
    }
}

#[test]
fn reject_points_one_ulp_outside_original_view() {
    let v = rect(0.0, 0.0, 1000.0, 1000.0);
    for width in 1..=32768 {
        assert_eq!(
            map_pointer(v, (width, 1), (0, 0), (0.0_f64.next_down(), 500.0)),
            None,
            "width={width}"
        );
        assert_eq!(
            map_pointer(v, (1, width), (0, 0), (500.0, 0.0_f64.next_down())),
            None,
            "height={width}"
        );
    }
}

#[test]
fn exact_binary_rational_reference_and_double_scale_property() {
    let mut seed = 0x5eed_u64;
    for _ in 0..2048 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let w = ((seed >> 16) % 32768 + 1) as u32;
        let h = ((seed >> 32) % 32768 + 1) as u32;
        let v = rect(-20.0, 40.0, f64::from(w) * 2.0, f64::from(h) * 2.0);
        for (nx, ny) in [
            (0_u32, 0_u32),
            (1024, 1024),
            (512, 512),
            (1, 1023),
            (367, 901),
        ] {
            let p = (
                v.x + v.w * f64::from(nx) / 1024.0,
                v.y + v.h * f64::from(ny) / 1024.0,
            );
            let expected = Some((
                -32768 + ((u64::from(w - 1) * u64::from(nx)) / 1024) as i32,
                -16384 + ((u64::from(h - 1) * u64::from(ny)) / 1024) as i32,
            ));
            assert_eq!(map_pointer(v, (w, h), (-32768, -16384), p), expected);
            assert_eq!(
                map_pointer(
                    rect(v.x * 2.0, v.y * 2.0, v.w * 2.0, v.h * 2.0),
                    (w, h),
                    (-32768, -16384),
                    (p.0 * 2.0, p.1 * 2.0)
                ),
                expected
            );
        }
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect { x, y, w, h }
}

#[test]
fn centered_landscape_and_closed_corners() {
    let v = rect(0.0, 0.0, 1000.0, 1000.0);
    assert_eq!(
        map_pointer(v, (1920, 1080), (-1920, 0), (500.0, 500.0)),
        Some((-961, 539))
    );
    for (p, expected) in [
        ((0.0, 218.75), (-1920, 0)),
        ((1000.0, 218.75), (-1, 0)),
        ((0.0, 781.25), (-1920, 1079)),
        ((1000.0, 781.25), (-1, 1079)),
    ] {
        assert_eq!(map_pointer(v, (1920, 1080), (-1920, 0), p), Some(expected));
    }
    for p in [
        (500.0, 218.74),
        (500.0, 781.26),
        (-0.01, 500.0),
        (1000.01, 500.0),
    ] {
        assert_eq!(map_pointer(v, (1920, 1080), (0, 0), p), None);
    }
}

#[test]
fn portrait_nonzero_view_origin_and_scale_invariance() {
    let v = rect(10.0, 20.0, 1000.0, 1000.0);
    for (p, expected) in [
        ((260.0, 20.0), (-100, -200)),
        ((760.0, 1020.0), (399, 799)),
        ((510.0, 520.0), (149, 299)),
    ] {
        assert_eq!(map_pointer(v, (500, 1000), (-100, -200), p), Some(expected));
        assert_eq!(
            map_pointer(
                rect(20.0, 40.0, 2000.0, 2000.0),
                (500, 1000),
                (-100, -200),
                (p.0 * 2.0, p.1 * 2.0)
            ),
            Some(expected)
        );
    }
    assert_eq!(map_pointer(v, (500, 1000), (0, 0), (259.9, 520.0)), None);
}

#[test]
fn one_pixel_and_frame_dimension_limits() {
    let v = rect(0.0, 0.0, 8.0, 8.0);
    for p in [(0.0, 0.0), (4.0, 4.0), (8.0, 8.0)] {
        assert_eq!(
            map_pointer(v, (1, 1), (i32::MIN, i32::MAX), p),
            Some((i32::MIN, i32::MAX))
        );
    }
    assert_eq!(
        map_pointer(v, (32768, 32768), (0, 0), (8.0, 8.0)),
        Some((32767, 32767))
    );
    for pixels in [(0, 1), (1, 0), (32769, 1), (1, 32769)] {
        assert_eq!(map_pointer(v, pixels, (0, 0), (4.0, 4.0)), None);
    }
}

#[test]
fn invalid_rects_points_and_overflowing_monitor_are_rejected() {
    let v = rect(0.0, 0.0, 8.0, 8.0);
    for bad in [0.0, -1.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        assert_eq!(
            map_pointer(rect(0.0, 0.0, bad, 8.0), (8, 8), (0, 0), (4.0, 4.0)),
            None
        );
        assert_eq!(
            map_pointer(rect(0.0, 0.0, 8.0, bad), (8, 8), (0, 0), (4.0, 4.0)),
            None
        );
    }
    for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        assert_eq!(
            map_pointer(rect(bad, 0.0, 8.0, 8.0), (8, 8), (0, 0), (4.0, 4.0)),
            None
        );
        assert_eq!(
            map_pointer(rect(0.0, bad, 8.0, 8.0), (8, 8), (0, 0), (4.0, 4.0)),
            None
        );
        assert_eq!(map_pointer(v, (8, 8), (0, 0), (bad, 4.0)), None);
        assert_eq!(map_pointer(v, (8, 8), (0, 0), (4.0, bad)), None);
    }
    assert_eq!(map_pointer(v, (8, 8), (i32::MAX - 6, 0), (0.0, 0.0)), None);
    assert_eq!(map_pointer(v, (8, 8), (0, i32::MAX - 6), (0.0, 0.0)), None);
    assert_eq!(
        map_pointer(v, (8, 8), (i32::MAX - 7, i32::MIN), (8.0, 8.0)),
        Some((i32::MAX, i32::MIN + 7))
    );
}

#[test]
fn degenerate_intermediate_arithmetic_is_rejected() {
    for v in [
        rect(f64::MAX, 0.0, f64::MAX, 8.0),
        rect(0.0, f64::MAX, 8.0, f64::MAX),
        rect(0.0, 0.0, f64::from_bits(1), 8.0),
        rect(1e300, 0.0, 8.0, 8.0),
        rect(0.0, 1e300, 8.0, 8.0),
    ] {
        assert_eq!(map_pointer(v, (8, 8), (0, 0), (v.x, v.y)), None);
    }
}

fn pixel_bounds(left: i32, top: i32, right: i32, bottom: i32) -> PixelBounds {
    PixelBounds {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn host_pointer_uses_virtual_desktop_origin_and_extent() {
    let desktop = pixel_bounds(-12, 20, 3, 28);
    let captured = pixel_bounds(-8, 22, 2, 26);
    for (point, (x, y)) in [((-8, 22), (17477, 16384)), ((1, 25), (56798, 40960))] {
        assert_eq!(
            normalize_host_pointer(captured, desktop, point),
            Some(NormalizedPointer { x, y }),
            "point={point:?}"
        );
    }
}

#[test]
fn host_pointer_rejects_points_outside_captured_monitor() {
    let desktop = pixel_bounds(-10, -20, 20, 30);
    let captured = pixel_bounds(-3, -7, 5, 11);
    // Each pixel is adjacent to a capture edge but still inside the desktop.
    for point in [(-4, 0), (5, 0), (0, -8), (0, 11)] {
        assert_eq!(
            normalize_host_pointer(captured, desktop, point),
            None,
            "point={point:?}"
        );
    }
}

#[test]
fn host_pointer_rejects_invalid_or_uncontained_bounds() {
    let desktop = pixel_bounds(0, 0, 10, 10);
    let captured = pixel_bounds(2, 2, 8, 8);
    let point = (3, 4);
    for invalid in [
        pixel_bounds(-1, 2, 8, 8),
        pixel_bounds(2, -1, 8, 8),
        pixel_bounds(2, 2, 11, 8),
        pixel_bounds(2, 2, 8, 11),
        pixel_bounds(3, 2, 3, 8),
        pixel_bounds(2, 4, 8, 4),
        pixel_bounds(8, 2, 2, 8),
        pixel_bounds(2, 8, 8, 2),
    ] {
        assert_eq!(
            normalize_host_pointer(invalid, desktop, point),
            None,
            "captured={invalid:?}"
        );
    }
    for invalid in [
        pixel_bounds(3, 0, 3, 10),
        pixel_bounds(0, 4, 10, 4),
        pixel_bounds(10, 0, 0, 10),
        pixel_bounds(0, 10, 10, 0),
        pixel_bounds(0, 0, 65_537, 10),
        pixel_bounds(0, 0, 10, 65_537),
        pixel_bounds(i32::MIN, 0, i32::MAX, 10),
        pixel_bounds(0, i32::MIN, 10, i32::MAX),
    ] {
        assert_eq!(
            normalize_host_pointer(captured, invalid, point),
            None,
            "desktop={invalid:?}"
        );
    }
}

#[test]
fn host_pointer_maps_corners_at_signed_edge_limits() {
    let l = i32::MIN;
    let r = l + 65_536;
    let b = i32::MAX;
    let t = b - 65_536;
    let full = pixel_bounds(l, t, r, b);
    let max = u16::MAX;
    for (point, (x, y)) in [
        ((l, t), (0, 0)),
        ((r - 1, t), (max, 0)),
        ((l, b - 1), (0, max)),
        ((r - 1, b - 1), (max, max)),
        ((l + 1, t + 1), (1, 1)),
        ((r - 2, b - 2), (max - 1, max - 1)),
    ] {
        assert_eq!(
            normalize_host_pointer(full, full, point),
            Some(NormalizedPointer { x, y }),
            "point={point:?}"
        );
    }
    for point in [(r, t), (l, b), (l, t - 1)] {
        assert_eq!(normalize_host_pointer(full, full, point), None);
    }
}

#[test]
fn host_pointer_round_trips_monotonically_in_portable_bins() {
    for extent in [1, 2, 3, 7, 1920, 32_769, 65_535, 65_536] {
        let (left, top) = (-101, -57);
        let full = pixel_bounds(left, top, left + extent, top + extent);
        let model_offset = |axis| i64::from(axis) * i64::from(extent) / 65_536;
        let mut previous = None;
        for dx in 0..extent {
            let dy = extent - 1 - dx;
            let n = normalize_host_pointer(full, full, (left + dx, top + dy)).unwrap();
            assert_eq!(
                (model_offset(n.x), model_offset(n.y)),
                (i64::from(dx), i64::from(dy)),
                "extent={extent}, offset=({dx}, {dy})"
            );
            if let Some((previous_x, previous_y)) = previous {
                assert!(previous_x < n.x && n.y < previous_y, "extent={extent}");
            } else {
                assert_eq!(n.x, 0);
                assert_eq!(n.y, if extent == 1 { 0 } else { u16::MAX });
            }
            if dx == extent - 1 {
                assert_eq!(n.x, if extent == 1 { 0 } else { u16::MAX });
                assert_eq!(n.y, 0);
            }
            previous = Some((n.x, n.y));
        }
    }
}
