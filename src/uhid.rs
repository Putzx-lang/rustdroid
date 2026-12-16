//! UHID (virtual physical HID devices) for keyboard and mouse.
//!
//! The report descriptors and report formats are byte-for-byte the ones
//! upstream scrcpy v5.0.1 uses (`app/src/hid/hid_keyboard.c` and
//! `hid_mouse.c`, themselves from the USB HID specification appendices):
//! an 8-byte boot-keyboard report (modifier byte, reserved byte, up to six
//! key usages, phantom state above that) and a 5-byte mouse report (five
//! button bits + padding, relative X, relative Y, vertical wheel, AC Pan
//! horizontal wheel, each axis a signed byte in -127..=127).
//!
//! Keeping the descriptor identical to upstream matters for the Xiaomi
//! pointer bug (Genymobile/scrcpy#6133): the descriptor is a plain,
//! spec-shaped relative mouse, so if the Android pointer still disappears
//! on a Xiaomi/POCO after an app captures the pointer, that is the
//! device's input stack, not a malformed report from here. What we can
//! control is on our side: create each device exactly once, never send a
//! report that does not match the descriptor, coalesce motion without
//! losing delta, release everything on focus loss, and destroy the
//! devices on a clean exit. The SDK inject mode remains the fallback.

/// UHID device id for the keyboard (upstream `SC_HID_ID_KEYBOARD`).
pub const HID_ID_KEYBOARD: u16 = 1;
/// UHID device id for the mouse (upstream `SC_HID_ID_MOUSE`).
pub const HID_ID_MOUSE: u16 = 2;

/// Boot keyboard report descriptor, verbatim from upstream scrcpy
/// `hid_keyboard.c` (USB HID 1.11 Appendix B.1).
pub const KEYBOARD_REPORT_DESC: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x05, 0x07, // Usage Page (Key Codes)
    0x19, 0xE0, // Usage Minimum (224)
    0x29, 0xE7, // Usage Maximum (231)
    0x15, 0x00, // Logical Minimum (0)
    0x25, 0x01, // Logical Maximum (1)
    0x75, 0x01, // Report Size (1)
    0x95, 0x08, // Report Count (8)
    0x81, 0x02, // Input (Data, Variable, Absolute): modifier byte
    0x75, 0x08, // Report Size (8)
    0x95, 0x01, // Report Count (1)
    0x81, 0x01, // Input (Constant): reserved byte
    0x05, 0x08, // Usage Page (LEDs)
    0x19, 0x01, // Usage Minimum (1)
    0x29, 0x05, // Usage Maximum (5)
    0x75, 0x01, // Report Size (1)
    0x95, 0x05, // Report Count (5)
    0x91, 0x02, // Output (Data, Variable, Absolute): LED report
    0x75, 0x03, // Report Size (3)
    0x95, 0x01, // Report Count (1)
    0x91, 0x01, // Output (Constant): LED padding
    0x05, 0x07, // Usage Page (Key Codes)
    0x19, 0x00, // Usage Minimum (0)
    0x29, 0x65, // Usage Maximum (101)
    0x15, 0x00, // Logical Minimum (0)
    0x25, 0x65, // Logical Maximum (101)
    0x75, 0x08, // Report Size (8)
    0x95, 0x06, // Report Count (6)
    0x81, 0x00, // Input (Data, Array): keys
    0xC0, // End Collection
];

/// Mouse report descriptor, verbatim from upstream scrcpy `hid_mouse.c`
/// (USB HID 1.11 Appendix E.10, plus AC Pan for horizontal scrolling).
pub const MOUSE_REPORT_DESC: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, // Usage (Pointer)
    0xA1, 0x00, // Collection (Physical)
    0x05, 0x09, // Usage Page (Buttons)
    0x19, 0x01, // Usage Minimum (1)
    0x29, 0x05, // Usage Maximum (5)
    0x15, 0x00, // Logical Minimum (0)
    0x25, 0x01, // Logical Maximum (1)
    0x95, 0x05, // Report Count (5)
    0x75, 0x01, // Report Size (1)
    0x81, 0x02, // Input (Data, Variable, Absolute): 5 button bits
    0x95, 0x01, // Report Count (1)
    0x75, 0x03, // Report Size (3)
    0x81, 0x01, // Input (Constant): 3 padding bits
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x30, // Usage (X)
    0x09, 0x31, // Usage (Y)
    0x09, 0x38, // Usage (Wheel)
    0x15, 0x81, // Logical Minimum (-127)
    0x25, 0x7F, // Logical Maximum (127)
    0x75, 0x08, // Report Size (8)
    0x95, 0x03, // Report Count (3)
    0x81, 0x06, // Input (Data, Variable, Relative): X, Y, Wheel
    0x05, 0x0C, // Usage Page (Consumer)
    0x0A, 0x38, 0x02, // Usage (AC Pan)
    0x15, 0x81, // Logical Minimum (-127)
    0x25, 0x7F, // Logical Maximum (127)
    0x75, 0x08, // Report Size (8)
    0x95, 0x01, // Report Count (1)
    0x81, 0x06, // Input (Data, Variable, Relative): AC Pan
    0xC0, // End Collection
    0xC0, // End Collection
];

pub const KEYBOARD_REPORT_SIZE: usize = 8;
pub const MOUSE_REPORT_SIZE: usize = 5;
const KEYBOARD_MAX_KEYS: usize = 6;
const HID_ERROR_ROLL_OVER: u8 = 0x01;

/// Modifier bits in keyboard report byte 0.
pub mod modifier {
    pub const LEFT_CTRL: u8 = 1 << 0;
    pub const LEFT_SHIFT: u8 = 1 << 1;
    pub const LEFT_ALT: u8 = 1 << 2;
    pub const LEFT_GUI: u8 = 1 << 3;
    pub const RIGHT_CTRL: u8 = 1 << 4;
    pub const RIGHT_SHIFT: u8 = 1 << 5;
    pub const RIGHT_ALT: u8 = 1 << 6;
    pub const RIGHT_GUI: u8 = 1 << 7;
}

/// Mouse button bits in mouse report byte 0 (bits 5..7 are padding, zero).
pub mod button {
    pub const LEFT: u8 = 1 << 0;
    pub const RIGHT: u8 = 1 << 1;
    pub const MIDDLE: u8 = 1 << 2;
    pub const X1: u8 = 1 << 3;
    pub const X2: u8 = 1 << 4;
}

/// State of the virtual keyboard. Reports are state snapshots: Android
/// diffs consecutive reports, so every change emits the full state and
/// key repeat is left to Android (repeat events are ignored upstream too).
#[derive(Default)]
pub struct KeyboardState {
    modifiers: u8,
    keys: Vec<u8>,
}

impl KeyboardState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.modifiers == 0 && self.keys.is_empty()
    }

    /// Apply a modifier change; returns the new report if state changed.
    pub fn set_modifier(&mut self, bit: u8, down: bool) -> Option<[u8; KEYBOARD_REPORT_SIZE]> {
        let before = self.modifiers;
        if down {
            self.modifiers |= bit;
        } else {
            self.modifiers &= !bit;
        }
        (self.modifiers != before).then(|| self.report())
    }

    /// Apply a key change; returns the new report if state changed.
    /// Usages above the descriptor maximum (101) are refused rather than
    /// sent malformed.
    pub fn set_key(&mut self, usage: u8, down: bool) -> Option<[u8; KEYBOARD_REPORT_SIZE]> {
        if usage == 0 || usage > 0x65 {
            return None;
        }
        let changed = if down {
            if self.keys.contains(&usage) {
                false
            } else {
                self.keys.push(usage);
                true
            }
        } else {
            let before = self.keys.len();
            self.keys.retain(|&key| key != usage);
            self.keys.len() != before
        };
        changed.then(|| self.report())
    }

    pub fn report(&self) -> [u8; KEYBOARD_REPORT_SIZE] {
        let mut report = [0u8; KEYBOARD_REPORT_SIZE];
        report[0] = self.modifiers;
        // report[1] is the reserved byte, always zero.
        if self.keys.len() > KEYBOARD_MAX_KEYS {
            // Phantom state, exactly like upstream.
            report[2..].fill(HID_ERROR_ROLL_OVER);
        } else {
            report[2..2 + self.keys.len()].copy_from_slice(&self.keys);
        }
        report
    }

    /// Release everything; returns the empty report if anything was held.
    pub fn release_all(&mut self) -> Option<[u8; KEYBOARD_REPORT_SIZE]> {
        if self.is_empty() {
            return None;
        }
        self.modifiers = 0;
        self.keys.clear();
        Some([0u8; KEYBOARD_REPORT_SIZE])
    }
}

/// State of the virtual mouse, with delta accumulation so a burst of raw
/// motion events becomes one report per UI batch instead of one report
/// per event (a 1000 Hz mouse must not flood the control socket), while
/// no delta is ever dropped the way absolute-move coalescing would.
#[derive(Default)]
pub struct MouseState {
    buttons: u8,
    pending_dx: i32,
    pending_dy: i32,
    /// Fractional wheel notches (hi-res wheels report < 120 per detent).
    pending_wheel: f32,
    pending_hwheel: f32,
}

impl MouseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_motion(&mut self, dx: i32, dy: i32) {
        // Clamp the accumulator so a stuck event source cannot build up
        // minutes of motion; +-4096 px per batch is already extreme.
        self.pending_dx = self.pending_dx.saturating_add(dx).clamp(-4096, 4096);
        self.pending_dy = self.pending_dy.saturating_add(dy).clamp(-4096, 4096);
    }

    /// Wheel deltas in Win32 units (120 per notch).
    pub fn add_wheel(&mut self, delta_x: i32, delta_y: i32) {
        self.pending_hwheel += delta_x as f32 / 120.0;
        self.pending_wheel += delta_y as f32 / 120.0;
    }

    /// Change a button and flush: the button report carries any pending
    /// motion/wheel with it, so ordering is preserved.
    pub fn set_button(&mut self, bit: u8, down: bool) -> Vec<[u8; MOUSE_REPORT_SIZE]> {
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.flush(true)
    }

    /// Emit reports for accumulated motion/wheel. `force` emits one
    /// report even when nothing moved (button changes, release).
    pub fn flush(&mut self, force: bool) -> Vec<[u8; MOUSE_REPORT_SIZE]> {
        let wheel = take_integer(&mut self.pending_wheel);
        let hwheel = take_integer(&mut self.pending_hwheel);
        let dx = std::mem::take(&mut self.pending_dx);
        let dy = std::mem::take(&mut self.pending_dy);
        mouse_reports(self.buttons, dx, dy, wheel, hwheel, force)
    }

    pub fn has_pending(&self) -> bool {
        self.pending_dx != 0
            || self.pending_dy != 0
            || self.pending_wheel.abs() >= 1.0
            || self.pending_hwheel.abs() >= 1.0
    }

    /// Release all buttons and drop pending motion (focus loss / exit).
    /// Returns the empty report if any button was held.
    pub fn release_all(&mut self) -> Option<[u8; MOUSE_REPORT_SIZE]> {
        self.pending_dx = 0;
        self.pending_dy = 0;
        self.pending_wheel = 0.0;
        self.pending_hwheel = 0.0;
        if self.buttons == 0 {
            return None;
        }
        self.buttons = 0;
        Some([0u8; MOUSE_REPORT_SIZE])
    }
}

fn take_integer(value: &mut f32) -> i32 {
    let integer = value.trunc();
    *value -= integer;
    integer as i32
}

/// Split motion into descriptor-legal reports: each axis is a signed
/// byte in -127..=127, so a large delta becomes several reports whose
/// deltas sum to the original instead of being clamped away.
pub fn mouse_reports(
    buttons: u8,
    mut dx: i32,
    mut dy: i32,
    mut wheel: i32,
    mut hwheel: i32,
    force: bool,
) -> Vec<[u8; MOUSE_REPORT_SIZE]> {
    let mut reports = Vec::new();
    loop {
        let step_x = dx.clamp(-127, 127);
        let step_y = dy.clamp(-127, 127);
        let step_wheel = wheel.clamp(-127, 127);
        let step_hwheel = hwheel.clamp(-127, 127);
        if step_x == 0 && step_y == 0 && step_wheel == 0 && step_hwheel == 0 {
            if force && reports.is_empty() {
                reports.push([buttons & 0x1f, 0, 0, 0, 0]);
            }
            break;
        }
        reports.push([
            buttons & 0x1f,
            step_x as i8 as u8,
            step_y as i8 as u8,
            step_wheel as i8 as u8,
            step_hwheel as i8 as u8,
        ]);
        dx -= step_x;
        dy -= step_y;
        wheel -= step_wheel;
        hwheel -= step_hwheel;
    }
    reports
}

/// What a physical key maps to in UHID mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidKey {
    Modifier(u8),
    Usage(u8),
}

/// Map a PS/2 set-1 scancode (plus the E0 extended flag) to a HID usage.
/// Scancodes describe the physical position, so the virtual keyboard
/// behaves like a real one regardless of the Windows layout; Android
/// applies its own layout. This also distinguishes left/right modifiers
/// and numpad keys, which virtual-key codes alone cannot.
pub fn hid_key_from_scancode(scancode: u8, extended: bool) -> Option<HidKey> {
    use modifier::*;
    if extended {
        return Some(match scancode {
            0x1c => HidKey::Usage(0x58), // numpad Enter
            0x1d => HidKey::Modifier(RIGHT_CTRL),
            0x35 => HidKey::Usage(0x54), // numpad /
            0x37 => HidKey::Usage(0x46), // PrintScreen
            0x38 => HidKey::Modifier(RIGHT_ALT),
            0x47 => HidKey::Usage(0x4a), // Home
            0x48 => HidKey::Usage(0x52), // Up
            0x49 => HidKey::Usage(0x4b), // PageUp
            0x4b => HidKey::Usage(0x50), // Left
            0x4d => HidKey::Usage(0x4f), // Right
            0x4f => HidKey::Usage(0x4d), // End
            0x50 => HidKey::Usage(0x51), // Down
            0x51 => HidKey::Usage(0x4e), // PageDown
            0x52 => HidKey::Usage(0x49), // Insert
            0x53 => HidKey::Usage(0x4c), // Delete
            0x5b => HidKey::Modifier(LEFT_GUI),
            0x5c => HidKey::Modifier(RIGHT_GUI),
            0x5d => HidKey::Usage(0x65), // Menu/Application
            _ => return None,
        });
    }
    Some(match scancode {
        0x01 => HidKey::Usage(0x29),                            // Esc
        0x02..=0x0a => HidKey::Usage(0x1e + (scancode - 0x02)), // 1..9
        0x0b => HidKey::Usage(0x27),                            // 0
        0x0c => HidKey::Usage(0x2d),                            // -
        0x0d => HidKey::Usage(0x2e),                            // =
        0x0e => HidKey::Usage(0x2a),                            // Backspace
        0x0f => HidKey::Usage(0x2b),                            // Tab
        0x10 => HidKey::Usage(0x14),                            // Q
        0x11 => HidKey::Usage(0x1a),                            // W
        0x12 => HidKey::Usage(0x08),                            // E
        0x13 => HidKey::Usage(0x15),                            // R
        0x14 => HidKey::Usage(0x17),                            // T
        0x15 => HidKey::Usage(0x1c),                            // Y
        0x16 => HidKey::Usage(0x18),                            // U
        0x17 => HidKey::Usage(0x0c),                            // I
        0x18 => HidKey::Usage(0x12),                            // O
        0x19 => HidKey::Usage(0x13),                            // P
        0x1a => HidKey::Usage(0x2f),                            // [
        0x1b => HidKey::Usage(0x30),                            // ]
        0x1c => HidKey::Usage(0x28),                            // Enter
        0x1d => HidKey::Modifier(LEFT_CTRL),
        0x1e => HidKey::Usage(0x04), // A
        0x1f => HidKey::Usage(0x16), // S
        0x20 => HidKey::Usage(0x07), // D
        0x21 => HidKey::Usage(0x09), // F
        0x22 => HidKey::Usage(0x0a), // G
        0x23 => HidKey::Usage(0x0b), // H
        0x24 => HidKey::Usage(0x0d), // J
        0x25 => HidKey::Usage(0x0e), // K
        0x26 => HidKey::Usage(0x0f), // L
        0x27 => HidKey::Usage(0x33), // ;
        0x28 => HidKey::Usage(0x34), // '
        0x29 => HidKey::Usage(0x35), // `
        0x2a => HidKey::Modifier(LEFT_SHIFT),
        0x2b => HidKey::Usage(0x31), // backslash
        0x2c => HidKey::Usage(0x1d), // Z
        0x2d => HidKey::Usage(0x1b), // X
        0x2e => HidKey::Usage(0x06), // C
        0x2f => HidKey::Usage(0x19), // V
        0x30 => HidKey::Usage(0x05), // B
        0x31 => HidKey::Usage(0x11), // N
        0x32 => HidKey::Usage(0x10), // M
        0x33 => HidKey::Usage(0x36), // ,
        0x34 => HidKey::Usage(0x37), // .
        0x35 => HidKey::Usage(0x38), // /
        0x36 => HidKey::Modifier(RIGHT_SHIFT),
        0x37 => HidKey::Usage(0x55), // numpad *
        0x38 => HidKey::Modifier(LEFT_ALT),
        0x39 => HidKey::Usage(0x2c),                            // Space
        0x3a => HidKey::Usage(0x39),                            // CapsLock
        0x3b..=0x44 => HidKey::Usage(0x3a + (scancode - 0x3b)), // F1..F10
        0x45 => HidKey::Usage(0x53),                            // NumLock
        0x46 => HidKey::Usage(0x47),                            // ScrollLock
        0x47 => HidKey::Usage(0x5f),                            // numpad 7
        0x48 => HidKey::Usage(0x60),                            // numpad 8
        0x49 => HidKey::Usage(0x61),                            // numpad 9
        0x4a => HidKey::Usage(0x56),                            // numpad -
        0x4b => HidKey::Usage(0x5c),                            // numpad 4
        0x4c => HidKey::Usage(0x5d),                            // numpad 5
        0x4d => HidKey::Usage(0x5e),                            // numpad 6
        0x4e => HidKey::Usage(0x57),                            // numpad +
        0x4f => HidKey::Usage(0x59),                            // numpad 1
        0x50 => HidKey::Usage(0x5a),                            // numpad 2
        0x51 => HidKey::Usage(0x5b),                            // numpad 3
        0x52 => HidKey::Usage(0x62),                            // numpad 0
        0x53 => HidKey::Usage(0x63),                            // numpad .
        0x56 => HidKey::Usage(0x64), // ISO extra key (between Shift and Z)
        0x57 => HidKey::Usage(0x44), // F11
        0x58 => HidKey::Usage(0x45), // F12
        _ => return None,
    })
}

/// Virtual-key fallback for keys without a standard scancode (media and
/// volume keys on laptop keyboards).
pub fn hid_key_from_vk(vk: u16) -> Option<HidKey> {
    Some(match vk {
        0x13 => HidKey::Usage(0x48), // Pause
        0xad => HidKey::Usage(0x7f), // Volume mute
        0xae => HidKey::Usage(0x81), // Volume down
        0xaf => HidKey::Usage(0x80), // Volume up
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_match_upstream_shape() {
        // Lengths of the upstream v5.0.1 descriptor arrays.
        assert_eq!(KEYBOARD_REPORT_DESC.len(), 63);
        assert_eq!(MOUSE_REPORT_DESC.len(), 67);
        // Both are balanced collections ending in End Collection.
        assert_eq!(KEYBOARD_REPORT_DESC.last(), Some(&0xc0));
        assert_eq!(MOUSE_REPORT_DESC.last(), Some(&0xc0));
        // Mouse axes are relative (Input Data,Variable,Relative = 0x06)
        // and buttons are five 1-bit fields with 3 padding bits.
        assert!(MOUSE_REPORT_DESC.windows(2).any(|w| w == [0x81, 0x06]));
        assert!(MOUSE_REPORT_DESC.windows(2).any(|w| w == [0x29, 0x05]));
    }

    #[test]
    fn keyboard_report_tracks_keys_and_modifiers() {
        let mut kb = KeyboardState::new();
        assert_eq!(
            kb.set_modifier(modifier::LEFT_SHIFT, true),
            Some([0x02, 0, 0, 0, 0, 0, 0, 0])
        );
        // A = usage 0x04, W = 0x1a.
        assert_eq!(kb.set_key(0x04, true), Some([0x02, 0, 0x04, 0, 0, 0, 0, 0]));
        assert_eq!(
            kb.set_key(0x1a, true),
            Some([0x02, 0, 0x04, 0x1a, 0, 0, 0, 0])
        );
        // Repeat / unchanged state emits nothing.
        assert_eq!(kb.set_key(0x1a, true), None);
        assert_eq!(
            kb.set_key(0x04, false),
            Some([0x02, 0, 0x1a, 0, 0, 0, 0, 0])
        );
        assert_eq!(kb.release_all(), Some([0; 8]));
        assert_eq!(kb.release_all(), None);
        // Out-of-descriptor usages are refused, never sent malformed.
        assert_eq!(kb.set_key(0x66, true), None);
        assert_eq!(kb.set_key(0, true), None);
    }

    #[test]
    fn keyboard_phantom_state_above_six_keys() {
        let mut kb = KeyboardState::new();
        for usage in 0x04..=0x0a {
            kb.set_key(usage, true);
        }
        assert_eq!(kb.report(), [0, 0, 1, 1, 1, 1, 1, 1]);
        kb.set_key(0x0a, false);
        assert_eq!(kb.report(), [0, 0, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn mouse_reports_split_large_deltas_without_loss() {
        let reports = mouse_reports(button::LEFT, 300, -200, 0, 0, false);
        assert_eq!(
            reports,
            vec![
                [1, 127, 0x81, 0, 0], // +127, -127
                [1, 127, 0xB7, 0, 0], // +127, -73
                [1, 46, 0, 0, 0],
            ]
        );
        let sum_x: i32 = reports.iter().map(|r| i32::from(r[1] as i8)).sum();
        let sum_y: i32 = reports.iter().map(|r| i32::from(r[2] as i8)).sum();
        assert_eq!((sum_x, sum_y), (300, -200));
        // Nothing pending and not forced: no report at all.
        assert!(mouse_reports(0, 0, 0, 0, 0, false).is_empty());
        // Forced (button change): exactly one zero-motion report, and
        // padding bits are always zero.
        assert_eq!(
            mouse_reports(0xff, 0, 0, 0, 0, true),
            vec![[0x1f, 0, 0, 0, 0]]
        );
    }

    #[test]
    fn mouse_state_accumulates_and_flushes() {
        let mut mouse = MouseState::new();
        mouse.add_motion(5, -4);
        mouse.add_motion(3, 1);
        assert!(mouse.has_pending());
        assert_eq!(mouse.flush(false), vec![[0, 8, 0xfd, 0, 0]]);
        assert!(!mouse.has_pending());
        // Button press carries pending motion and wheel.
        mouse.add_motion(2, 2);
        mouse.add_wheel(0, 120);
        assert_eq!(
            mouse.set_button(button::RIGHT, true),
            vec![[button::RIGHT, 2, 2, 1, 0]]
        );
        // Fractional wheel accumulates until a whole notch.
        mouse.add_wheel(-60, 60);
        assert_eq!(mouse.flush(false), Vec::<[u8; 5]>::new());
        mouse.add_wheel(-60, 60);
        assert_eq!(mouse.flush(false), vec![[button::RIGHT, 0, 0, 1, 0xff]]);
        assert_eq!(mouse.release_all(), Some([0; 5]));
        assert_eq!(mouse.release_all(), None);
    }

    #[test]
    fn scancode_mapping_is_physical() {
        assert_eq!(
            hid_key_from_scancode(0x1e, false),
            Some(HidKey::Usage(0x04))
        ); // A
        assert_eq!(
            hid_key_from_scancode(0x11, false),
            Some(HidKey::Usage(0x1a))
        ); // W
        assert_eq!(
            hid_key_from_scancode(0x39, false),
            Some(HidKey::Usage(0x2c))
        ); // Space
        assert_eq!(
            hid_key_from_scancode(0x2a, false),
            Some(HidKey::Modifier(modifier::LEFT_SHIFT))
        );
        assert_eq!(
            hid_key_from_scancode(0x36, false),
            Some(HidKey::Modifier(modifier::RIGHT_SHIFT))
        );
        assert_eq!(
            hid_key_from_scancode(0x1d, true),
            Some(HidKey::Modifier(modifier::RIGHT_CTRL))
        );
        assert_eq!(
            hid_key_from_scancode(0x38, true),
            Some(HidKey::Modifier(modifier::RIGHT_ALT))
        );
        assert_eq!(hid_key_from_scancode(0x48, true), Some(HidKey::Usage(0x52))); // Up
        assert_eq!(
            hid_key_from_scancode(0x48, false),
            Some(HidKey::Usage(0x60))
        ); // numpad 8
        assert_eq!(
            hid_key_from_scancode(0x01, false),
            Some(HidKey::Usage(0x29))
        ); // Esc
        assert_eq!(hid_key_from_scancode(0x00, false), None);
        assert_eq!(hid_key_from_vk(0xaf), Some(HidKey::Usage(0x80))); // volume up
    }
}
