//! Translating window input into scrcpy control messages.
//!
//! Mouse bindings (documented in the README): left button is a finger
//! (down/drag/up, hover when not pressed), right button is Android Back,
//! middle button is Home, X1 (mouse back) is App Switch and X2 (mouse
//! forward) expands the notification panel. The wheel scrolls at the
//! cursor. Keyboard: special keys become Android keycodes, printable text
//! is injected as Unicode text (so layouts/accents work), and Ctrl+C/X/V
//! bridge the clipboard. `--raw-keys` switches letters/digits to raw
//! Android keycodes for games that need key hold/repeat semantics.

use crate::control::{self, keycode, meta};
use crate::cursor::CursorTracker;
use crate::geometry::{self, Rect};
use crate::uhid::{self, HidKey, KeyboardState, MouseState};
use crate::win32::{InputEvent, MouseButton};

/// What the UI loop should do with a translated event.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlAction {
    /// Send these bytes on the control socket; `coalesce` marks mouse
    /// moves that may replace a still-pending move.
    Send { bytes: Vec<u8>, coalesce: bool },
    /// Ctrl+C / Ctrl+X: ask the device to copy/cut; the resulting device
    /// clipboard message is mirrored to the PC clipboard by the UI loop.
    DeviceCopy { cut: bool },
    /// Ctrl+V: read the PC clipboard and set+paste it on the device.
    PasteFromPc,
    /// Capture/release the PC mouse for UHID relative mode.
    SetMouseCapture(bool),
}

const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0d;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12; // Alt
const VK_PAUSE: u16 = 0x13;
const VK_CAPITAL: u16 = 0x14;
const VK_ESCAPE: u16 = 0x1b;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21; // PageUp
const VK_NEXT: u16 = 0x22; // PageDown
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_DELETE: u16 = 0x2e;
const VK_LWIN: u16 = 0x5b;
const VK_RWIN: u16 = 0x5c;
const VK_NUMPAD0: u16 = 0x60;
const VK_MULTIPLY: u16 = 0x6a;
const VK_ADD: u16 = 0x6b;
const VK_SUBTRACT: u16 = 0x6d;
const VK_DECIMAL: u16 = 0x6e;
const VK_DIVIDE: u16 = 0x6f;
const VK_F1: u16 = 0x70;
const VK_LSHIFT: u16 = 0xa0;
const VK_RSHIFT: u16 = 0xa1;
const VK_LCONTROL: u16 = 0xa2;
const VK_RCONTROL: u16 = 0xa3;
const VK_LMENU: u16 = 0xa4;
const VK_RMENU: u16 = 0xa5;
const VK_VOLUME_MUTE: u16 = 0xad;
const VK_VOLUME_DOWN: u16 = 0xae;
const VK_VOLUME_UP: u16 = 0xaf;
const VK_OEM_1: u16 = 0xba; // ;:
const VK_OEM_PLUS: u16 = 0xbb;
const VK_OEM_COMMA: u16 = 0xbc;
const VK_OEM_MINUS: u16 = 0xbd;
const VK_OEM_PERIOD: u16 = 0xbe;
const VK_OEM_2: u16 = 0xbf; // /?
const VK_OEM_3: u16 = 0xc0; // `~
const VK_OEM_4: u16 = 0xdb; // [{
const VK_OEM_5: u16 = 0xdc; // \|
const VK_OEM_6: u16 = 0xdd; // ]}
const VK_OEM_7: u16 = 0xde; // '"

#[derive(Default)]
struct Modifiers {
    shift_left: bool,
    shift_right: bool,
    ctrl_left: bool,
    ctrl_right: bool,
    alt_left: bool,
    alt_right: bool,
    meta_left: bool,
    meta_right: bool,
}

impl Modifiers {
    fn shift(&self) -> bool {
        self.shift_left || self.shift_right
    }
    fn ctrl(&self) -> bool {
        self.ctrl_left || self.ctrl_right
    }
    fn alt(&self) -> bool {
        self.alt_left || self.alt_right
    }
    fn meta_key(&self) -> bool {
        self.meta_left || self.meta_right
    }
    fn any_shortcut_modifier(&self) -> bool {
        self.ctrl() || self.alt() || self.meta_key()
    }

    fn metastate(&self) -> u32 {
        let mut state = 0;
        if self.shift() {
            state |= meta::SHIFT_ON;
        }
        if self.shift_left {
            state |= meta::SHIFT_LEFT_ON;
        }
        if self.shift_right {
            state |= meta::SHIFT_RIGHT_ON;
        }
        if self.alt() {
            state |= meta::ALT_ON;
        }
        if self.alt_left {
            state |= meta::ALT_LEFT_ON;
        }
        if self.alt_right {
            state |= meta::ALT_RIGHT_ON;
        }
        if self.ctrl() {
            state |= meta::CTRL_ON;
        }
        if self.ctrl_left {
            state |= meta::CTRL_LEFT_ON;
        }
        if self.ctrl_right {
            state |= meta::CTRL_RIGHT_ON;
        }
        if self.meta_key() {
            state |= meta::META_ON;
        }
        if self.meta_left {
            state |= meta::META_LEFT_ON;
        }
        if self.meta_right {
            state |= meta::META_RIGHT_ON;
        }
        state
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

pub struct InputMapper {
    /// Current video frame size; control positions live in this space.
    screen_width: u32,
    screen_height: u32,
    /// Letterboxed picture rectangle in window coordinates.
    rect: Option<Rect>,
    touch_down: bool,
    last_device_pos: (i32, i32),
    modifiers: Modifiers,
    /// Android keycodes currently held, so focus loss can release them.
    pressed_keys: Vec<u32>,
    raw_keys: bool,
    keyboard_uhid: bool,
    mouse_uhid: bool,
    uhid_keyboard: KeyboardState,
    uhid_mouse: MouseState,
    /// UHID mouse capture is active (PC cursor hidden/clipped).
    mouse_captured: bool,
    /// Swallow the release of the click that started capture.
    swallow_capture_click_up: bool,
    /// Synthetic cursor estimate for devices where the Android
    /// pointer stays invisible in UHID mode (see cursor.rs).
    cursor_overlay: bool,
    cursor: CursorTracker,
}

impl InputMapper {
    pub fn new(
        raw_keys: bool,
        keyboard_uhid: bool,
        mouse_uhid: bool,
        cursor_overlay: bool,
        cursor_sensitivity: f32,
    ) -> Self {
        Self {
            screen_width: 0,
            screen_height: 0,
            rect: None,
            touch_down: false,
            last_device_pos: (0, 0),
            modifiers: Modifiers::default(),
            pressed_keys: Vec::new(),
            raw_keys,
            keyboard_uhid,
            mouse_uhid,
            uhid_keyboard: KeyboardState::new(),
            uhid_mouse: MouseState::new(),
            mouse_captured: false,
            swallow_capture_click_up: false,
            cursor_overlay,
            cursor: CursorTracker::new(cursor_sensitivity),
        }
    }

    /// Synthetic cursor tip in window coordinates, when it should be
    /// drawn: UHID mouse captured and overlay enabled.
    pub fn cursor_overlay_pos(&self) -> Option<(i32, i32)> {
        if !self.mouse_uhid || !self.mouse_captured || !self.cursor_overlay {
            return None;
        }
        self.rect.map(|rect| self.cursor.window_pos(rect))
    }

    #[cfg(test)]
    pub fn mouse_captured(&self) -> bool {
        self.mouse_captured
    }

    fn uhid_keyboard_action(&self, report: [u8; uhid::KEYBOARD_REPORT_SIZE]) -> ControlAction {
        ControlAction::Send {
            bytes: control::encode_uhid_input(uhid::HID_ID_KEYBOARD, &report),
            coalesce: false,
        }
    }

    fn uhid_mouse_actions(
        &self,
        reports: Vec<[u8; uhid::MOUSE_REPORT_SIZE]>,
    ) -> Vec<ControlAction> {
        reports
            .into_iter()
            .map(|report| ControlAction::Send {
                bytes: control::encode_uhid_input(uhid::HID_ID_MOUSE, &report),
                // Relative reports must never replace each other.
                coalesce: false,
            })
            .collect()
    }

    /// Flush accumulated UHID mouse motion. Called once per UI batch so
    /// a high-polling-rate mouse becomes at most a few reports per
    /// frame, with no delta lost.
    pub fn flush_mouse(&mut self) -> Vec<ControlAction> {
        if !self.mouse_uhid || !self.mouse_captured || !self.uhid_mouse.has_pending() {
            return Vec::new();
        }
        let reports = self.uhid_mouse.flush(false);
        self.uhid_mouse_actions(reports)
    }

    /// Release UHID mouse capture (Ctrl+Alt, focus/capture loss, exit):
    /// buttons up on the device, PC cursor back. Never leaves the user
    /// locked in or a button stuck on Android.
    fn release_mouse_capture(&mut self) -> Vec<ControlAction> {
        if !self.mouse_captured {
            return Vec::new();
        }
        self.mouse_captured = false;
        self.swallow_capture_click_up = false;
        let mut actions = Vec::new();
        if let Some(report) = self.uhid_mouse.release_all() {
            actions.extend(self.uhid_mouse_actions(vec![report]));
        } else {
            // Still drop pending motion so it cannot jump on recapture.
            self.uhid_mouse.release_all();
        }
        actions.push(ControlAction::SetMouseCapture(false));
        actions
    }

    /// Update the video size / picture rectangle. Returns a CANCEL action
    /// when a touch was in progress across a size change: the server drops
    /// events whose size no longer matches, so the old touch must be ended
    /// explicitly with the *old* size before switching.
    pub fn set_geometry(
        &mut self,
        screen_width: u32,
        screen_height: u32,
        rect: Option<Rect>,
    ) -> Vec<ControlAction> {
        let mut actions = Vec::new();
        if self.touch_down
            && (screen_width != self.screen_width || screen_height != self.screen_height)
            && self.screen_width > 0
        {
            actions.push(ControlAction::Send {
                bytes: control::encode_touch(
                    control::ACTION_CANCEL,
                    control::POINTER_ID_MOUSE,
                    self.last_device_pos.0,
                    self.last_device_pos.1,
                    self.screen_width,
                    self.screen_height,
                    1.0,
                    0,
                    0,
                ),
                coalesce: false,
            });
            self.touch_down = false;
        }
        self.screen_width = screen_width;
        self.screen_height = screen_height;
        self.rect = rect;
        actions
    }

    fn map(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let rect = self.rect?;
        if self.screen_width == 0 || self.screen_height == 0 {
            return None;
        }
        Some(geometry::map_point(
            rect,
            self.screen_width,
            self.screen_height,
            x,
            y,
        ))
    }

    fn inside(&self, x: i32, y: i32) -> bool {
        self.rect.is_some_and(|rect| geometry::inside(rect, x, y))
    }

    fn touch(&self, action: u8, x: i32, y: i32, action_button: u32, buttons: u32) -> Vec<u8> {
        control::encode_touch(
            action,
            control::POINTER_ID_MOUSE,
            x,
            y,
            self.screen_width,
            self.screen_height,
            1.0,
            action_button,
            buttons,
        )
    }

    pub fn handle(&mut self, event: InputEvent) -> Vec<ControlAction> {
        match event {
            InputEvent::MouseButton {
                button, down, x, y, ..
            } => self.mouse_button(button, down, x, y),
            InputEvent::MouseMove { x, y, buttons } => self.mouse_move(x, y, buttons),
            InputEvent::Wheel {
                x,
                y,
                delta_x,
                delta_y,
                buttons,
            } => {
                if self.mouse_uhid {
                    if !self.mouse_captured {
                        return Vec::new();
                    }
                    self.uhid_mouse.add_wheel(delta_x, delta_y);
                    let reports = self.uhid_mouse.flush(false);
                    return self.uhid_mouse_actions(reports);
                }
                if !self.inside(x, y) {
                    return Vec::new();
                }
                let Some((dev_x, dev_y)) = self.map(x, y) else {
                    return Vec::new();
                };
                vec![ControlAction::Send {
                    bytes: control::encode_scroll(
                        dev_x,
                        dev_y,
                        self.screen_width,
                        self.screen_height,
                        delta_x as f32 / 120.0,
                        delta_y as f32 / 120.0,
                        buttons & 1,
                    ),
                    coalesce: false,
                }]
            }
            InputEvent::Key {
                vk,
                down,
                repeat,
                extended,
                scancode,
            } => self.key(vk, down, repeat, extended, scancode),
            InputEvent::Char(ch) => {
                // In raw-keys mode letters already went out as keycodes;
                // text would double-type. Shortcut combos produce control
                // chars, which the window layer already filters.
                if self.raw_keys || self.keyboard_uhid || self.modifiers.any_shortcut_modifier() {
                    return Vec::new();
                }
                let mut text = [0u8; 4];
                vec![ControlAction::Send {
                    bytes: control::encode_text(ch.encode_utf8(&mut text)),
                    coalesce: false,
                }]
            }
            InputEvent::FocusLost => self.release_all(),
            InputEvent::MouseRelative { dx, dy } => {
                if self.mouse_uhid && self.mouse_captured {
                    self.uhid_mouse.add_motion(dx, dy);
                    // Same deltas drive the synthetic cursor estimate.
                    self.cursor
                        .apply_delta(dx, dy, self.screen_width, self.screen_height);
                }
                // Emitted by flush_mouse() once per UI batch.
                Vec::new()
            }
            InputEvent::CaptureLost => self.release_mouse_capture(),
        }
    }

    fn mouse_button(
        &mut self,
        button: MouseButton,
        down: bool,
        x: i32,
        y: i32,
    ) -> Vec<ControlAction> {
        if self.mouse_uhid {
            return self.uhid_mouse_button(button, down, x, y);
        }
        match button {
            MouseButton::Left => {
                if down {
                    if self.touch_down || !self.inside(x, y) {
                        return Vec::new();
                    }
                    let Some((dev_x, dev_y)) = self.map(x, y) else {
                        return Vec::new();
                    };
                    self.touch_down = true;
                    self.last_device_pos = (dev_x, dev_y);
                    vec![ControlAction::Send {
                        bytes: self.touch(control::ACTION_DOWN, dev_x, dev_y, 1, 1),
                        coalesce: false,
                    }]
                } else {
                    if !self.touch_down {
                        return Vec::new();
                    }
                    let (dev_x, dev_y) = self.map(x, y).unwrap_or(self.last_device_pos);
                    self.touch_down = false;
                    self.last_device_pos = (dev_x, dev_y);
                    vec![ControlAction::Send {
                        bytes: self.touch(control::ACTION_UP, dev_x, dev_y, 1, 0),
                        coalesce: false,
                    }]
                }
            }
            // Navigation bindings fire on press, like upstream scrcpy.
            MouseButton::Right if down => vec![ControlAction::Send {
                bytes: control::encode_key_press(keycode::BACK, 0),
                coalesce: false,
            }],
            MouseButton::Middle if down => vec![ControlAction::Send {
                bytes: control::encode_key_press(keycode::HOME, 0),
                coalesce: false,
            }],
            MouseButton::X1 if down => vec![ControlAction::Send {
                bytes: control::encode_key_press(keycode::APP_SWITCH, 0),
                coalesce: false,
            }],
            MouseButton::X2 if down => vec![ControlAction::Send {
                // EXPAND_NOTIFICATION_PANEL
                bytes: vec![5],
                coalesce: false,
            }],
            _ => Vec::new(),
        }
    }

    fn uhid_mouse_button(
        &mut self,
        button: MouseButton,
        down: bool,
        x: i32,
        y: i32,
    ) -> Vec<ControlAction> {
        if !self.mouse_captured {
            // First left click on the picture captures the mouse; the
            // click itself is swallowed so it does not also click on
            // Android. Clicks on the letterbox bars do nothing.
            if down && button == MouseButton::Left && self.inside(x, y) {
                self.mouse_captured = true;
                self.swallow_capture_click_up = true;
                // Real pointer position is unknown on capture; the
                // estimate starts from the middle (Ctrl+Shift+R
                // recenters it later if it drifts).
                self.cursor.reset_center();
                return vec![ControlAction::SetMouseCapture(true)];
            }
            return Vec::new();
        }
        if !down && button == MouseButton::Left && self.swallow_capture_click_up {
            self.swallow_capture_click_up = false;
            return Vec::new();
        }
        let bit = match button {
            MouseButton::Left => uhid::button::LEFT,
            MouseButton::Right => uhid::button::RIGHT,
            MouseButton::Middle => uhid::button::MIDDLE,
            MouseButton::X1 => uhid::button::X1,
            MouseButton::X2 => uhid::button::X2,
        };
        let reports = self.uhid_mouse.set_button(bit, down);
        self.uhid_mouse_actions(reports)
    }

    fn mouse_move(&mut self, x: i32, y: i32, buttons: u32) -> Vec<ControlAction> {
        if self.mouse_uhid {
            // Relative Raw Input drives the Android pointer; absolute
            // moves would double-count and stop at the window edge.
            return Vec::new();
        }
        if self.touch_down {
            if buttons & 1 == 0 {
                // The button was released outside our capture: end the
                // touch instead of leaving a finger stuck on the phone.
                let (dev_x, dev_y) = self.map(x, y).unwrap_or(self.last_device_pos);
                self.touch_down = false;
                return vec![ControlAction::Send {
                    bytes: self.touch(control::ACTION_UP, dev_x, dev_y, 1, 0),
                    coalesce: false,
                }];
            }
            let Some((dev_x, dev_y)) = self.map(x, y) else {
                return Vec::new();
            };
            if (dev_x, dev_y) == self.last_device_pos {
                return Vec::new();
            }
            self.last_device_pos = (dev_x, dev_y);
            vec![ControlAction::Send {
                bytes: self.touch(control::ACTION_MOVE, dev_x, dev_y, 0, 1),
                coalesce: true,
            }]
        } else if self.inside(x, y) {
            let Some((dev_x, dev_y)) = self.map(x, y) else {
                return Vec::new();
            };
            if (dev_x, dev_y) == self.last_device_pos {
                return Vec::new();
            }
            self.last_device_pos = (dev_x, dev_y);
            vec![ControlAction::Send {
                bytes: self.touch(control::ACTION_HOVER_MOVE, dev_x, dev_y, 0, 0),
                coalesce: true,
            }]
        } else {
            Vec::new()
        }
    }

    fn update_modifier(&mut self, vk: u16, down: bool) -> bool {
        let slot = match vk {
            VK_LSHIFT => &mut self.modifiers.shift_left,
            VK_RSHIFT => &mut self.modifiers.shift_right,
            VK_SHIFT => &mut self.modifiers.shift_left,
            VK_LCONTROL => &mut self.modifiers.ctrl_left,
            VK_RCONTROL => &mut self.modifiers.ctrl_right,
            VK_CONTROL => &mut self.modifiers.ctrl_left,
            VK_LMENU => &mut self.modifiers.alt_left,
            VK_RMENU => &mut self.modifiers.alt_right,
            VK_MENU => &mut self.modifiers.alt_left,
            VK_LWIN => &mut self.modifiers.meta_left,
            VK_RWIN => &mut self.modifiers.meta_right,
            _ => return false,
        };
        *slot = down;
        true
    }

    fn key(
        &mut self,
        vk: u16,
        down: bool,
        repeat: u16,
        extended: bool,
        scancode: u8,
    ) -> Vec<ControlAction> {
        let is_modifier = self.update_modifier(vk, down);

        // Ctrl+Alt releases UHID mouse capture. Checked before anything
        // is forwarded so the combination itself never reaches Android
        // as a stuck modifier: release_all below clears held keys.
        if self.mouse_uhid
            && self.mouse_captured
            && down
            && self.modifiers.ctrl()
            && self.modifiers.alt()
        {
            let mut actions = self.release_mouse_capture();
            if self.keyboard_uhid {
                if let Some(report) = self.uhid_keyboard.release_all() {
                    actions.push(self.uhid_keyboard_action(report));
                }
            }
            return actions;
        }

        // Ctrl+Shift+R recenters the synthetic cursor while captured.
        // Intercepted before forwarding (like Ctrl+Alt above, which
        // cannot be extended into a chord because it releases on the
        // second modifier). The matching key-up is harmless: the key
        // was never pressed on the device.
        if self.mouse_uhid
            && self.mouse_captured
            && down
            && vk == 0x52 // R
            && self.modifiers.ctrl()
            && self.modifiers.shift()
            && !self.modifiers.alt()
        {
            self.cursor.reset_center();
            return Vec::new();
        }

        if self.keyboard_uhid {
            return self.uhid_key(vk, down, repeat, extended, scancode);
        }

        if is_modifier {
            return Vec::new();
        }

        // Clipboard shortcuts (on press only).
        if down && self.modifiers.ctrl() && !self.modifiers.alt() {
            match vk {
                0x43 => return vec![ControlAction::DeviceCopy { cut: false }], // C
                0x58 => return vec![ControlAction::DeviceCopy { cut: true }],  // X
                0x56 => return vec![ControlAction::PasteFromPc],               // V
                _ => {}
            }
        }

        let Some(android_keycode) = android_keycode(vk) else {
            return Vec::new();
        };

        // Printable keys without a shortcut modifier are typed as Unicode
        // text via Char events (correct for any layout), unless raw-keys
        // mode asks for keycodes. Special keys always use keycodes.
        let printable = is_printable_vk(vk);
        if printable && !self.raw_keys && !self.modifiers.any_shortcut_modifier() {
            return Vec::new();
        }

        if down {
            if !self.pressed_keys.contains(&android_keycode) {
                self.pressed_keys.push(android_keycode);
            }
            let repeat_count = u32::from(repeat.saturating_sub(1));
            vec![ControlAction::Send {
                bytes: control::encode_keycode(
                    control::ACTION_DOWN,
                    android_keycode,
                    repeat_count,
                    self.modifiers.metastate(),
                ),
                coalesce: false,
            }]
        } else {
            self.pressed_keys.retain(|&k| k != android_keycode);
            vec![ControlAction::Send {
                bytes: control::encode_keycode(
                    control::ACTION_UP,
                    android_keycode,
                    0,
                    self.modifiers.metastate(),
                ),
                coalesce: false,
            }]
        }
    }

    fn uhid_key(
        &mut self,
        vk: u16,
        down: bool,
        repeat: u16,
        extended: bool,
        scancode: u8,
    ) -> Vec<ControlAction> {
        // Clipboard bridge stays, as in SDK mode: Ctrl+C/X/V talk to the
        // PC clipboard instead of reaching Android as plain keys. This
        // is the one deliberate exception to "physical keyboard".
        if down && self.modifiers.ctrl() && !self.modifiers.alt() {
            match vk {
                0x43 => return vec![ControlAction::DeviceCopy { cut: false }],
                0x58 => return vec![ControlAction::DeviceCopy { cut: true }],
                0x56 => return vec![ControlAction::PasteFromPc],
                _ => {}
            }
        }
        // Android repeats held HID keys itself; repeat events would
        // only resend the identical report.
        if down && repeat > 1 {
            return Vec::new();
        }
        let Some(key) =
            uhid::hid_key_from_scancode(scancode, extended).or_else(|| uhid::hid_key_from_vk(vk))
        else {
            return Vec::new();
        };
        let report = match key {
            HidKey::Modifier(bit) => self.uhid_keyboard.set_modifier(bit, down),
            HidKey::Usage(usage) => self.uhid_keyboard.set_key(usage, down),
        };
        report
            .map(|report| vec![self.uhid_keyboard_action(report)])
            .unwrap_or_default()
    }

    /// Focus loss / shutdown: never leave a finger or key stuck on the
    /// phone.
    pub fn release_all(&mut self) -> Vec<ControlAction> {
        let mut actions = Vec::new();
        if self.touch_down && self.screen_width > 0 {
            actions.push(ControlAction::Send {
                bytes: self.touch(
                    control::ACTION_CANCEL,
                    self.last_device_pos.0,
                    self.last_device_pos.1,
                    0,
                    0,
                ),
                coalesce: false,
            });
            self.touch_down = false;
        }
        for keycode in self.pressed_keys.drain(..) {
            actions.push(ControlAction::Send {
                bytes: control::encode_keycode(control::ACTION_UP, keycode, 0, 0),
                coalesce: false,
            });
        }
        if self.keyboard_uhid {
            if let Some(report) = self.uhid_keyboard.release_all() {
                actions.push(self.uhid_keyboard_action(report));
            }
        }
        if self.mouse_uhid {
            actions.extend(self.release_mouse_capture());
            // Buttons held without capture (should not happen) still
            // get released on the device.
            if let Some(report) = self.uhid_mouse.release_all() {
                actions.extend(self.uhid_mouse_actions(vec![report]));
            }
        }
        self.modifiers.clear();
        actions
    }
}

fn is_printable_vk(vk: u16) -> bool {
    // A-Z, 0-9, space, numpad, OEM punctuation.
    matches!(vk, 0x30..=0x39 | 0x41..=0x5a | VK_SPACE | VK_NUMPAD0..=VK_DIVIDE
        | VK_OEM_1 | VK_OEM_PLUS | VK_OEM_COMMA | VK_OEM_MINUS | VK_OEM_PERIOD
        | VK_OEM_2 | VK_OEM_3 | VK_OEM_4 | VK_OEM_5 | VK_OEM_6 | VK_OEM_7)
}

/// Windows virtual-key -> Android keycode for keys we inject as keycodes.
fn android_keycode(vk: u16) -> Option<u32> {
    Some(match vk {
        VK_BACK => keycode::DEL,
        VK_TAB => keycode::TAB,
        VK_RETURN => keycode::ENTER,
        VK_ESCAPE => keycode::BACK,
        VK_SPACE => keycode::SPACE,
        VK_PRIOR => keycode::PAGE_UP,
        VK_NEXT => keycode::PAGE_DOWN,
        VK_END => 123,  // MOVE_END
        VK_HOME => 122, // MOVE_HOME
        VK_LEFT => keycode::DPAD_LEFT,
        VK_UP => keycode::DPAD_UP,
        VK_RIGHT => keycode::DPAD_RIGHT,
        VK_DOWN => keycode::DPAD_DOWN,
        VK_DELETE => keycode::FORWARD_DEL,
        VK_VOLUME_MUTE => 164,
        VK_VOLUME_DOWN => keycode::VOLUME_DOWN,
        VK_VOLUME_UP => keycode::VOLUME_UP,
        VK_PAUSE => 127, // MEDIA_PAUSE
        VK_CAPITAL => 115,
        // Letters A-Z -> 29..=54, digits 0-9 -> 7..=16.
        0x41..=0x5a => 29 + u32::from(vk - 0x41),
        0x30..=0x39 => 7 + u32::from(vk - 0x30),
        VK_NUMPAD0..=0x69 => 144 + u32::from(vk - VK_NUMPAD0), // NUMPAD_0..
        VK_MULTIPLY => 155,
        VK_ADD => 157,
        VK_SUBTRACT => 156,
        VK_DECIMAL => 158,
        VK_DIVIDE => 154,
        VK_OEM_1 => 74,     // SEMICOLON
        VK_OEM_PLUS => 70,  // EQUALS
        VK_OEM_COMMA => 55, // COMMA
        VK_OEM_MINUS => 69, // MINUS
        VK_OEM_PERIOD => 56,
        VK_OEM_2 => 76, // SLASH
        VK_OEM_3 => 68, // GRAVE
        VK_OEM_4 => 71, // LEFT_BRACKET
        VK_OEM_5 => 73, // BACKSLASH
        VK_OEM_6 => 72, // RIGHT_BRACKET
        VK_OEM_7 => 75, // APOSTROPHE
        // F1..F12 -> MENU-ish function keys Android understands (F1=131..).
        VK_F1..=0x7b => 131 + u32::from(vk - VK_F1),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapper() -> InputMapper {
        let mut mapper = InputMapper::new(false, false, false, true, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(460, 1024, 460, 1024));
        mapper
    }

    fn send_bytes(actions: &[ControlAction]) -> Vec<u8> {
        match &actions[0] {
            ControlAction::Send { bytes, .. } => bytes.clone(),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn left_click_is_touch_down_up() {
        let mut mapper = mapper();
        let down = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 230,
            y: 512,
            buttons: 1,
        });
        assert_eq!(send_bytes(&down)[0], control::TYPE_INJECT_TOUCH);
        assert_eq!(send_bytes(&down)[1], control::ACTION_DOWN);
        let up = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
            x: 230,
            y: 512,
            buttons: 0,
        });
        assert_eq!(send_bytes(&up)[1], control::ACTION_UP);
    }

    #[test]
    fn click_on_letterbox_bar_is_ignored() {
        let mut mapper = InputMapper::new(false, false, false, true, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(1280, 720, 460, 1024));
        let actions = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 10,
            y: 360,
            buttons: 1,
        });
        assert!(actions.is_empty());
    }

    #[test]
    fn drag_moves_coalesce_and_release_outside_ends_touch() {
        let mut mapper = mapper();
        mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 100,
            y: 100,
            buttons: 1,
        });
        let mv = mapper.handle(InputEvent::MouseMove {
            x: 120,
            y: 140,
            buttons: 1,
        });
        assert!(matches!(mv[0], ControlAction::Send { coalesce: true, .. }));
        // Button released outside capture: move with no buttons ends touch.
        let end = mapper.handle(InputEvent::MouseMove {
            x: 500,
            y: 140,
            buttons: 0,
        });
        assert_eq!(send_bytes(&end)[1], control::ACTION_UP);
    }

    #[test]
    fn right_middle_x_buttons_are_navigation() {
        let mut mapper = mapper();
        for (button, expected_keycode) in [
            (MouseButton::Right, keycode::BACK),
            (MouseButton::Middle, keycode::HOME),
            (MouseButton::X1, keycode::APP_SWITCH),
        ] {
            let actions = mapper.handle(InputEvent::MouseButton {
                button,
                down: true,
                x: 230,
                y: 512,
                buttons: 0,
            });
            let bytes = send_bytes(&actions);
            assert_eq!(bytes[0], control::TYPE_INJECT_KEYCODE);
            assert_eq!(
                u32::from_be_bytes(bytes[2..6].try_into().unwrap()),
                expected_keycode
            );
        }
    }

    #[test]
    fn wheel_scrolls_at_cursor() {
        let mut mapper = mapper();
        let actions = mapper.handle(InputEvent::Wheel {
            x: 230,
            y: 512,
            delta_x: 0,
            delta_y: 120,
            buttons: 0,
        });
        let bytes = send_bytes(&actions);
        assert_eq!(bytes[0], control::TYPE_INJECT_SCROLL);
        assert_eq!(&bytes[15..17], &[0x08, 0x00]); // vscroll +1 notch
    }

    #[test]
    fn typing_uses_unicode_text_special_keys_use_keycodes() {
        let mut mapper = mapper();
        // 'a' key event alone sends nothing; the Char event types it.
        assert!(
            mapper
                .handle(InputEvent::Key {
                    vk: 0x41,
                    down: true,
                    repeat: 1,
                    extended: false,
                    scancode: 0
                })
                .is_empty()
        );
        let text = mapper.handle(InputEvent::Char('é'));
        assert_eq!(send_bytes(&text)[0], control::TYPE_INJECT_TEXT);
        // Backspace is a keycode.
        let back = mapper.handle(InputEvent::Key {
            vk: VK_BACK,
            down: true,
            repeat: 1,
            extended: false,
            scancode: 0,
        });
        let bytes = send_bytes(&back);
        assert_eq!(bytes[0], control::TYPE_INJECT_KEYCODE);
        assert_eq!(
            u32::from_be_bytes(bytes[2..6].try_into().unwrap()),
            keycode::DEL
        );
    }

    #[test]
    fn ctrl_shortcuts_bridge_clipboard_and_keycodes_carry_metastate() {
        let mut mapper = mapper();
        mapper.handle(InputEvent::Key {
            vk: VK_LCONTROL,
            down: true,
            repeat: 1,
            extended: false,
            scancode: 0,
        });
        assert_eq!(
            mapper.handle(InputEvent::Key {
                vk: 0x43,
                down: true,
                repeat: 1,
                extended: false,
                scancode: 0
            }),
            vec![ControlAction::DeviceCopy { cut: false }]
        );
        assert_eq!(
            mapper.handle(InputEvent::Key {
                vk: 0x56,
                down: true,
                repeat: 1,
                extended: false,
                scancode: 0
            }),
            vec![ControlAction::PasteFromPc]
        );
        // Ctrl+A goes as a keycode with CTRL metastate.
        let actions = mapper.handle(InputEvent::Key {
            vk: 0x41,
            down: true,
            repeat: 1,
            extended: false,
            scancode: 0,
        });
        let bytes = send_bytes(&actions);
        let metastate = u32::from_be_bytes(bytes[10..14].try_into().unwrap());
        assert_ne!(metastate & meta::CTRL_ON, 0);
        assert_ne!(metastate & meta::CTRL_LEFT_ON, 0);
    }

    #[test]
    fn focus_loss_releases_touch_and_keys() {
        let mut mapper = mapper();
        mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 100,
            y: 100,
            buttons: 1,
        });
        mapper.handle(InputEvent::Key {
            vk: VK_BACK,
            down: true,
            repeat: 1,
            extended: false,
            scancode: 0,
        });
        let actions = mapper.handle(InputEvent::FocusLost);
        assert_eq!(actions.len(), 2);
        assert_eq!(send_bytes(&actions)[1], control::ACTION_CANCEL);
    }

    #[test]
    fn rotation_cancels_touch_with_old_size() {
        let mut mapper = mapper();
        mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 100,
            y: 100,
            buttons: 1,
        });
        let actions = mapper.set_geometry(1024, 460, geometry::fit_rect(460, 1024, 1024, 460));
        let bytes = send_bytes(&actions);
        assert_eq!(bytes[1], control::ACTION_CANCEL);
        // Old screen size 460x1024 in the position field.
        assert_eq!(&bytes[18..22], &[0x01, 0xcc, 0x04, 0x00]);
    }

    #[test]
    fn raw_keys_mode_sends_letter_keycodes() {
        let mut mapper = InputMapper::new(true, false, false, true, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(460, 1024, 460, 1024));
        let actions = mapper.handle(InputEvent::Key {
            vk: 0x57, // W
            down: true,
            repeat: 1,
            extended: false,
            scancode: 0,
        });
        let bytes = send_bytes(&actions);
        assert_eq!(
            u32::from_be_bytes(bytes[2..6].try_into().unwrap()),
            29 + 22 // KEYCODE_W
        );
        assert!(mapper.handle(InputEvent::Char('w')).is_empty());
    }
    fn uhid_mapper() -> InputMapper {
        let mut mapper = InputMapper::new(false, true, true, true, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(460, 1024, 460, 1024));
        mapper
    }

    fn key_event(vk: u16, down: bool, scancode: u8) -> InputEvent {
        InputEvent::Key {
            vk,
            down,
            repeat: 1,
            extended: false,
            scancode,
        }
    }

    #[test]
    fn uhid_keyboard_sends_hid_reports_not_text() {
        let mut mapper = uhid_mapper();
        // Shift (scancode 0x2a) then A (0x1e).
        let actions = mapper.handle(key_event(VK_LSHIFT, true, 0x2a));
        assert_eq!(
            send_bytes(&actions),
            vec![13, 0, 1, 0, 8, 0x02, 0, 0, 0, 0, 0, 0, 0]
        );
        let actions = mapper.handle(key_event(0x41, true, 0x1e));
        assert_eq!(
            send_bytes(&actions),
            vec![13, 0, 1, 0, 8, 0x02, 0, 0x04, 0, 0, 0, 0, 0]
        );
        // Char events never double-type in UHID mode.
        assert!(mapper.handle(InputEvent::Char('A')).is_empty());
        // Esc is a real HID Escape (0x29), not Android Back.
        let actions = mapper.handle(key_event(VK_ESCAPE, true, 0x01));
        assert_eq!(send_bytes(&actions)[8], 0x29);
        // Focus loss releases everything with one empty report.
        let actions = mapper.handle(InputEvent::FocusLost);
        assert_eq!(
            send_bytes(&actions),
            vec![13, 0, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn uhid_mouse_capture_click_motion_and_release() {
        let mut mapper = uhid_mapper();
        // Motion before capture is ignored; first click only captures.
        mapper.handle(InputEvent::MouseRelative { dx: 50, dy: 50 });
        assert!(mapper.flush_mouse().is_empty());
        let actions = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 230,
            y: 512,
            buttons: 1,
        });
        assert_eq!(actions, vec![ControlAction::SetMouseCapture(true)]);
        // The capture click's release is swallowed.
        assert!(
            mapper
                .handle(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: false,
                    x: 230,
                    y: 512,
                    buttons: 0,
                })
                .is_empty()
        );
        // Relative motion accumulates and flushes as one report.
        mapper.handle(InputEvent::MouseRelative { dx: 5, dy: -4 });
        mapper.handle(InputEvent::MouseRelative { dx: 3, dy: 1 });
        let actions = mapper.flush_mouse();
        assert_eq!(send_bytes(&actions), vec![13, 0, 2, 0, 5, 0, 8, 0xfd, 0, 0]);
        // Right button is a real HID button, not Back.
        let actions = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Right,
            down: true,
            x: 230,
            y: 512,
            buttons: 2,
        });
        assert_eq!(send_bytes(&actions), vec![13, 0, 2, 0, 5, 2, 0, 0, 0, 0]);
        // Wheel is a HID wheel report.
        let actions = mapper.handle(InputEvent::Wheel {
            x: 230,
            y: 512,
            delta_x: 0,
            delta_y: -120,
            buttons: 2,
        });
        assert_eq!(send_bytes(&actions), vec![13, 0, 2, 0, 5, 2, 0, 0, 0xff, 0]);
        // Ctrl+Alt releases capture and un-sticks buttons/modifiers.
        mapper.handle(key_event(VK_LCONTROL, true, 0x1d));
        let actions = mapper.handle(key_event(VK_LMENU, true, 0x38));
        assert!(actions.contains(&ControlAction::SetMouseCapture(false)));
        assert!(!mapper.mouse_captured());
        // Empty mouse + empty keyboard reports were sent.
        let sent: Vec<Vec<u8>> = actions
            .iter()
            .filter_map(|a| match a {
                ControlAction::Send { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .collect();
        assert!(sent.contains(&vec![13, 0, 2, 0, 5, 0, 0, 0, 0, 0]));
        assert!(sent.contains(&vec![13, 0, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn uhid_mouse_click_on_letterbox_does_not_capture() {
        let mut mapper = InputMapper::new(false, false, true, true, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(1280, 720, 460, 1024));
        let actions = mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 10,
            y: 360,
            buttons: 1,
        });
        assert!(actions.is_empty());
        assert!(!mapper.mouse_captured());
    }
    #[test]
    fn cursor_overlay_tracks_capture_motion_and_reset() {
        let mut mapper = uhid_mapper();
        // Not drawn before capture.
        assert_eq!(mapper.cursor_overlay_pos(), None);
        mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 230,
            y: 512,
            buttons: 1,
        });
        // Starts at the picture center (460x1024 session, exact fit).
        assert_eq!(mapper.cursor_overlay_pos(), Some((230, 512)));
        mapper.handle(InputEvent::MouseRelative { dx: 46, dy: -102 });
        let (x, y) = mapper.cursor_overlay_pos().unwrap();
        assert!((x - 276).abs() <= 1, "x={x}");
        assert!((y - 410).abs() <= 2, "y={y}");
        // Ctrl+Shift+R recenters and is not forwarded to Android.
        mapper.handle(key_event(VK_LCONTROL, true, 0x1d));
        mapper.handle(key_event(VK_LSHIFT, true, 0x2a));
        let actions = mapper.handle(key_event(0x52, true, 0x13)); // R
        assert!(actions.is_empty());
        assert_eq!(mapper.cursor_overlay_pos(), Some((230, 512)));
        assert!(mapper.mouse_captured());
        // Release hides the overlay again.
        mapper.handle(InputEvent::CaptureLost);
        assert_eq!(mapper.cursor_overlay_pos(), None);
    }

    #[test]
    fn cursor_overlay_can_be_disabled() {
        let mut mapper = InputMapper::new(false, true, true, false, 1.0);
        mapper.set_geometry(460, 1024, geometry::fit_rect(460, 1024, 460, 1024));
        mapper.handle(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 230,
            y: 512,
            buttons: 1,
        });
        assert!(mapper.mouse_captured());
        assert_eq!(mapper.cursor_overlay_pos(), None);
    }
}
