//! Aspect-preserving layout of the device picture inside the window.
//!
//! The old pipeline scaled every frame to the exact client size, so resizing
//! the window (or rotating the phone) distorted the picture and would have
//! made mouse->touch mapping wrong. Frames are now fitted into the client
//! area with letterbox bars, and input points are mapped through the same
//! rectangle, so what the user clicks is what the phone receives.

/// A rectangle in window client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Fit `src` (device picture) inside `client` (window area), centered,
/// preserving aspect ratio. Returns `None` for degenerate sizes.
pub fn fit_rect(
    client_width: u32,
    client_height: u32,
    src_width: u32,
    src_height: u32,
) -> Option<Rect> {
    if client_width == 0 || client_height == 0 || src_width == 0 || src_height == 0 {
        return None;
    }
    // Compare aspect ratios without floats: client is wider than src when
    // client_w / client_h > src_w / src_h.
    let (width, height) = if u64::from(client_width) * u64::from(src_height)
        > u64::from(client_height) * u64::from(src_width)
    {
        // Height-limited: bars on the sides.
        let width =
            (u64::from(client_height) * u64::from(src_width) / u64::from(src_height)).max(1) as u32;
        (width.min(client_width), client_height)
    } else {
        let height =
            (u64::from(client_width) * u64::from(src_height) / u64::from(src_width)).max(1) as u32;
        (client_width, height.min(client_height))
    };
    Some(Rect {
        x: ((client_width - width) / 2) as i32,
        y: ((client_height - height) / 2) as i32,
        width,
        height,
    })
}

/// Map a point in window client coordinates to device picture coordinates.
///
/// Points on the letterbox bars are clamped to the nearest picture edge, so
/// a drag that leaves the picture still produces a sane touch position
/// instead of being dropped mid-gesture. `screen_width`/`screen_height` in
/// the control protocol are the *video* dimensions, and the position is in
/// that same space.
pub fn map_point(rect: Rect, src_width: u32, src_height: u32, x: i32, y: i32) -> (i32, i32) {
    if rect.width == 0 || rect.height == 0 || src_width == 0 || src_height == 0 {
        return (0, 0);
    }
    let rel_x = (x - rect.x).clamp(0, rect.width.saturating_sub(1) as i32) as u64;
    let rel_y = (y - rect.y).clamp(0, rect.height.saturating_sub(1) as i32) as u64;
    // Round to nearest so the picture edges map to the device edges
    // (edge swipes must reach x = width - 1).
    let dev_x = (rel_x * u64::from(src_width) + u64::from(rect.width) / 2) / u64::from(rect.width);
    let dev_y =
        (rel_y * u64::from(src_height) + u64::from(rect.height) / 2) / u64::from(rect.height);
    (
        dev_x.min(u64::from(src_width - 1)) as i32,
        dev_y.min(u64::from(src_height - 1)) as i32,
    )
}

/// True when the point is on the picture itself (not on a letterbox bar).
pub fn inside(rect: Rect, x: i32, y: i32) -> bool {
    x >= rect.x && y >= rect.y && x < rect.x + rect.width as i32 && y < rect.y + rect.height as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_aspect_fills_client() {
        assert_eq!(
            fit_rect(460, 1024, 460, 1024),
            Some(Rect {
                x: 0,
                y: 0,
                width: 460,
                height: 1024
            })
        );
    }

    #[test]
    fn wide_window_gets_side_bars() {
        // 16:9 window, portrait phone: height-limited.
        let rect = fit_rect(1280, 720, 460, 1024).unwrap();
        assert_eq!(rect.height, 720);
        assert_eq!(rect.width, 720 * 460 / 1024);
        assert_eq!(rect.x, (1280 - rect.width) as i32 / 2);
        assert_eq!(rect.y, 0);
    }

    #[test]
    fn tall_window_gets_top_bottom_bars() {
        // Landscape phone (rotated) in a portrait window.
        let rect = fit_rect(460, 1024, 1024, 460).unwrap();
        assert_eq!(rect.width, 460);
        assert_eq!(rect.height, 460 * 460 / 1024);
        assert!(rect.y > 0);
    }

    #[test]
    fn degenerate_sizes_are_none() {
        assert_eq!(fit_rect(0, 100, 460, 1024), None);
        assert_eq!(fit_rect(100, 100, 0, 1024), None);
    }

    #[test]
    fn maps_corners_and_center() {
        let rect = fit_rect(1280, 720, 460, 1024).unwrap();
        assert_eq!(map_point(rect, 460, 1024, rect.x, rect.y), (0, 0));
        let (cx, cy) = map_point(
            rect,
            460,
            1024,
            rect.x + rect.width as i32 / 2,
            rect.y + rect.height as i32 / 2,
        );
        assert!((cx - 230).abs() <= 1, "cx={cx}");
        assert!((cy - 512).abs() <= 2, "cy={cy}");
        let (ex, ey) = map_point(
            rect,
            460,
            1024,
            rect.x + rect.width as i32 - 1,
            rect.y + rect.height as i32 - 1,
        );
        assert!(ex >= 455 && ex < 460, "ex={ex}");
        assert!(ey >= 1015 && ey < 1024, "ey={ey}");
    }

    #[test]
    fn letterbox_points_clamp_to_edge() {
        let rect = fit_rect(1280, 720, 460, 1024).unwrap();
        assert!(!inside(rect, 0, 360));
        assert_eq!(map_point(rect, 460, 1024, 0, 360).0, 0);
        assert_eq!(map_point(rect, 460, 1024, 1279, 360).0, 459);
    }
}
