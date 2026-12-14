use union_core::geometry::{Rect, map_pointer};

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
