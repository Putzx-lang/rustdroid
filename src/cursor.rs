//! Client-side synthetic cursor for UHID mouse mode.
//!
//! On some Xiaomi/POCO devices the Android pointer never becomes
//! visible in UHID/AOA mouse mode even though motion works (the same
//! symptom as Genymobile/scrcpy#6133, which also happens with real USB
//! hardware, i.e. it is the device input stack, not the client). The
//! PC cursor is hidden while captured, so without help the user is
//! aiming blind. This tracker estimates where the Android pointer is
//! from the same relative Raw Input deltas that are sent to the
//! device, and the renderers draw a small arrow there.
//!
//! Honest limitation: Android applies its own pointer speed and
//! acceleration, which the client cannot observe, and the video
//! session may be downscaled relative to the display. The estimate
//! therefore drifts, especially on fast flicks. `--cursor-sensitivity`
//! calibrates the linear part and Ctrl+Shift+R recenters the estimate;
//! pushing the mouse hard into a corner also re-syncs that axis,
//! because both pointers clamp at the same edge.

use crate::geometry::Rect;

/// Arrow polygon (tip at 0,0), shared by the D3D11 and GDI painters.
/// Two triangles for the head, two for the tail stem: 12 vertices,
/// drawn once scaled-up in black (outline) and once in white.
pub const CURSOR_TRIANGLES: [(f32, f32); 12] = [
    // Head.
    (0.0, 0.0),
    (0.0, 16.0),
    (11.0, 11.0),
    (0.0, 0.0),
    (11.0, 11.0),
    (6.0, 10.0),
    // Tail stem.
    (6.0, 10.0),
    (9.0, 19.0),
    (12.0, 17.0),
    (6.0, 10.0),
    (12.0, 17.0),
    (8.0, 9.0),
];

/// Arrow outline (tip at 0,0) for the GDI Polygon painter; same
/// shape as [`CURSOR_TRIANGLES`].
pub const CURSOR_OUTLINE: [(f32, f32); 7] = [
    (0.0, 0.0),
    (0.0, 16.0),
    (5.0, 12.0),
    (8.0, 19.0),
    (11.0, 17.0),
    (8.0, 11.0),
    (12.0, 11.0),
];

/// Estimated Android pointer position, in normalized picture
/// coordinates (0..=1 on both axes) so window resizes and session
/// size changes (rotation) keep the relative position.
#[derive(Debug, Clone)]
pub struct CursorTracker {
    x: f32,
    y: f32,
    sensitivity: f32,
}

impl CursorTracker {
    pub fn new(sensitivity: f32) -> Self {
        Self {
            x: 0.5,
            y: 0.5,
            sensitivity: if sensitivity.is_finite() && sensitivity > 0.0 {
                sensitivity
            } else {
                1.0
            },
        }
    }

    /// Back to the middle of the picture. Used on capture (the real
    /// pointer position is unknown then) and on the reset hotkey.
    pub fn reset_center(&mut self) {
        self.x = 0.5;
        self.y = 0.5;
    }

    /// Apply one relative-motion delta. `session_width`/`session_height`
    /// are the video dimensions the deltas are scaled against; the
    /// sensitivity factor absorbs both Android pointer speed and any
    /// display-vs-session downscale.
    pub fn apply_delta(&mut self, dx: i32, dy: i32, session_width: u32, session_height: u32) {
        if session_width == 0 || session_height == 0 {
            return;
        }
        self.x = (self.x + dx as f32 * self.sensitivity / session_width as f32).clamp(0.0, 1.0);
        self.y = (self.y + dy as f32 * self.sensitivity / session_height as f32).clamp(0.0, 1.0);
    }

    #[cfg(test)]
    pub fn normalized(&self) -> (f32, f32) {
        (self.x, self.y)
    }

    /// Tip position in window client coordinates inside the
    /// letterboxed picture `rect`, clamped to the picture.
    pub fn window_pos(&self, rect: Rect) -> (i32, i32) {
        let max_x = rect.x + rect.width.saturating_sub(1) as i32;
        let max_y = rect.y + rect.height.saturating_sub(1) as i32;
        let x = rect.x + (self.x * rect.width as f32).round() as i32;
        let y = rect.y + (self.y * rect.height as f32).round() as i32;
        (x.clamp(rect.x, max_x), y.clamp(rect.y, max_y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::fit_rect;

    #[test]
    fn starts_and_resets_at_center() {
        let mut tracker = CursorTracker::new(1.0);
        assert_eq!(tracker.normalized(), (0.5, 0.5));
        tracker.apply_delta(100, -50, 720, 1600);
        assert_ne!(tracker.normalized(), (0.5, 0.5));
        tracker.reset_center();
        assert_eq!(tracker.normalized(), (0.5, 0.5));
    }

    #[test]
    fn delta_scales_with_sensitivity_and_session() {
        let mut tracker = CursorTracker::new(1.0);
        tracker.apply_delta(72, 160, 720, 1600);
        let (x, y) = tracker.normalized();
        assert!((x - 0.6).abs() < 1e-6, "x={x}");
        assert!((y - 0.6).abs() < 1e-6, "y={y}");

        // Half sensitivity moves half as far for the same counts.
        let mut tracker = CursorTracker::new(0.5);
        tracker.apply_delta(72, 160, 720, 1600);
        let (x, y) = tracker.normalized();
        assert!((x - 0.55).abs() < 1e-6, "x={x}");
        assert!((y - 0.55).abs() < 1e-6, "y={y}");
    }

    #[test]
    fn clamps_at_picture_edges() {
        let mut tracker = CursorTracker::new(1.0);
        tracker.apply_delta(100_000, -100_000, 720, 1600);
        assert_eq!(tracker.normalized(), (1.0, 0.0));
        tracker.apply_delta(-100_000, 100_000, 720, 1600);
        assert_eq!(tracker.normalized(), (0.0, 1.0));
    }

    #[test]
    fn degenerate_session_is_ignored() {
        let mut tracker = CursorTracker::new(1.0);
        tracker.apply_delta(100, 100, 0, 0);
        assert_eq!(tracker.normalized(), (0.5, 0.5));
        // Invalid sensitivity falls back to 1.0 instead of NaN poison.
        let mut tracker = CursorTracker::new(f32::NAN);
        tracker.apply_delta(72, 0, 720, 1600);
        assert!(tracker.normalized().0.is_finite());
    }

    #[test]
    fn window_pos_maps_through_letterbox() {
        // Portrait phone in a wide window: side bars.
        let rect = fit_rect(1280, 720, 460, 1024).unwrap();
        let mut tracker = CursorTracker::new(1.0);
        let (x, y) = tracker.window_pos(rect);
        assert!((x - (rect.x + rect.width as i32 / 2)).abs() <= 1, "x={x}");
        assert_eq!(y, 360);
        // Corners stay on the picture, never on the bars.
        tracker.apply_delta(-100_000, -100_000, 460, 1024);
        assert_eq!(tracker.window_pos(rect), (rect.x, rect.y));
        tracker.apply_delta(100_000, 100_000, 460, 1024);
        assert_eq!(
            tracker.window_pos(rect),
            (
                rect.x + rect.width as i32 - 1,
                rect.y + rect.height as i32 - 1
            )
        );
    }
}
