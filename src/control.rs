//! scrcpy control protocol (client -> device) and device messages.
//!
//! Layouts verified against upstream v5.0.1 `control_msg.c` /
//! `ControlMessageReader.java` / `DeviceMessageWriter.java`: one type byte
//! plus a fixed payload per type, all integers big-endian, strings are a
//! u32 byte length followed by UTF-8 with no terminator. Positions are in
//! *video frame* coordinates and carry the frame size; the server scales to
//! the physical display and drops events whose size does not match the
//! current video size, so callers must track session-packet size changes.

#![allow(dead_code)] // protocol constants kept complete

use std::io::Read;

use anyhow::{Context, Result, bail};

pub const TYPE_INJECT_KEYCODE: u8 = 0;
pub const TYPE_INJECT_TEXT: u8 = 1;
pub const TYPE_INJECT_TOUCH: u8 = 2;
pub const TYPE_INJECT_SCROLL: u8 = 3;
pub const TYPE_BACK_OR_SCREEN_ON: u8 = 4;
pub const TYPE_GET_CLIPBOARD: u8 = 8;
pub const TYPE_SET_CLIPBOARD: u8 = 9;
// Enum order in upstream v5.0.1 control_msg.h.
pub const TYPE_UHID_CREATE: u8 = 12;
pub const TYPE_UHID_INPUT: u8 = 13;
pub const TYPE_UHID_DESTROY: u8 = 14;
pub const TYPE_START_APP: u8 = 16;

pub const ACTION_DOWN: u8 = 0;
pub const ACTION_UP: u8 = 1;
pub const ACTION_MOVE: u8 = 2;
pub const ACTION_CANCEL: u8 = 3;
pub const ACTION_HOVER_MOVE: u8 = 7;

/// Mouse pointer id understood by the server (gets hover + secondary buttons;
/// a primary-only click is still treated as a finger).
pub const POINTER_ID_MOUSE: u64 = u64::MAX; // -1
/// Generic finger pointer id.
pub const POINTER_ID_FINGER: u64 = u64::MAX - 1; // -2

pub const BUTTON_PRIMARY: u32 = 1;
pub const BUTTON_SECONDARY: u32 = 2;
pub const BUTTON_TERTIARY: u32 = 4;
pub const BUTTON_BACK: u32 = 8;
pub const BUTTON_FORWARD: u32 = 16;

/// Android keycodes used by the keyboard/mouse bindings.
pub mod keycode {
    pub const HOME: u32 = 3;
    pub const BACK: u32 = 4;
    pub const DPAD_UP: u32 = 19;
    pub const DPAD_DOWN: u32 = 20;
    pub const DPAD_LEFT: u32 = 21;
    pub const DPAD_RIGHT: u32 = 22;
    pub const DPAD_CENTER: u32 = 23;
    pub const VOLUME_UP: u32 = 24;
    pub const VOLUME_DOWN: u32 = 25;
    pub const POWER: u32 = 26;
    pub const TAB: u32 = 61;
    pub const SPACE: u32 = 62;
    pub const ENTER: u32 = 66;
    pub const DEL: u32 = 67; // backspace
    pub const MENU: u32 = 82;
    pub const PAGE_UP: u32 = 92;
    pub const PAGE_DOWN: u32 = 93;
    pub const ESCAPE: u32 = 111;
    pub const FORWARD_DEL: u32 = 112;
    pub const APP_SWITCH: u32 = 187;
}

/// Android metastate bits.
pub mod meta {
    pub const SHIFT_ON: u32 = 0x01;
    pub const ALT_ON: u32 = 0x02;
    pub const SHIFT_LEFT_ON: u32 = 0x40;
    pub const SHIFT_RIGHT_ON: u32 = 0x80;
    pub const ALT_LEFT_ON: u32 = 0x10;
    pub const ALT_RIGHT_ON: u32 = 0x20;
    pub const CTRL_ON: u32 = 0x1000;
    pub const CTRL_LEFT_ON: u32 = 0x2000;
    pub const CTRL_RIGHT_ON: u32 = 0x4000;
    pub const META_ON: u32 = 0x1_0000;
    pub const META_LEFT_ON: u32 = 0x2_0000;
    pub const META_RIGHT_ON: u32 = 0x4_0000;
}

const MAX_TEXT_BYTES: usize = 300;
const MAX_CLIPBOARD_BYTES: usize = 262_130;

fn put_position(out: &mut Vec<u8>, x: i32, y: i32, screen_width: u32, screen_height: u32) {
    out.extend_from_slice(&x.to_be_bytes());
    out.extend_from_slice(&y.to_be_bytes());
    out.extend_from_slice(&(screen_width.min(u32::from(u16::MAX)) as u16).to_be_bytes());
    out.extend_from_slice(&(screen_height.min(u32::from(u16::MAX)) as u16).to_be_bytes());
}

/// Truncate to at most `max` bytes without splitting a UTF-8 codepoint.
fn truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn encode_keycode(action: u8, keycode: u32, repeat: u32, metastate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(14);
    out.push(TYPE_INJECT_KEYCODE);
    out.push(action);
    out.extend_from_slice(&keycode.to_be_bytes());
    out.extend_from_slice(&repeat.to_be_bytes());
    out.extend_from_slice(&metastate.to_be_bytes());
    out
}

/// Convenience: a full key press (DOWN then UP) as one buffer, so the pair
/// is written atomically and can never be split by queue coalescing.
pub fn encode_key_press(keycode: u32, metastate: u32) -> Vec<u8> {
    let mut out = encode_keycode(ACTION_DOWN, keycode, 0, metastate);
    out.extend_from_slice(&encode_keycode(ACTION_UP, keycode, 0, metastate));
    out
}

pub fn encode_back_or_screen_on(action: u8) -> Vec<u8> {
    vec![TYPE_BACK_OR_SCREEN_ON, action]
}

pub fn encode_text(text: &str) -> Vec<u8> {
    let text = truncate_utf8(text, MAX_TEXT_BYTES);
    let mut out = Vec::with_capacity(5 + text.len());
    out.push(TYPE_INJECT_TEXT);
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

#[allow(clippy::too_many_arguments)]
pub fn encode_touch(
    action: u8,
    pointer_id: u64,
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    pressure: f32,
    action_button: u32,
    buttons: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.push(TYPE_INJECT_TOUCH);
    out.push(action);
    out.extend_from_slice(&pointer_id.to_be_bytes());
    put_position(&mut out, x, y, screen_width, screen_height);
    let pressure = (pressure.clamp(0.0, 1.0) * 65536.0) as u32;
    out.extend_from_slice(&(pressure.min(0xffff) as u16).to_be_bytes());
    out.extend_from_slice(&action_button.to_be_bytes());
    out.extend_from_slice(&buttons.to_be_bytes());
    out
}

/// Scroll values are logical notches in [-16, 16], encoded as fixed point.
fn encode_scroll_value(value: f32) -> i16 {
    let clamped = value.clamp(-16.0, 16.0);
    let raw = (clamped / 16.0 * 32768.0) as i32; // truncates toward zero
    raw.clamp(-32768, 32767) as i16
}

pub fn encode_scroll(
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    hscroll: f32,
    vscroll: f32,
    buttons: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(21);
    out.push(TYPE_INJECT_SCROLL);
    put_position(&mut out, x, y, screen_width, screen_height);
    out.extend_from_slice(&encode_scroll_value(hscroll).to_be_bytes());
    out.extend_from_slice(&encode_scroll_value(vscroll).to_be_bytes());
    out.extend_from_slice(&buttons.to_be_bytes());
    out
}

pub fn encode_get_clipboard(copy_key: u8) -> Vec<u8> {
    vec![TYPE_GET_CLIPBOARD, copy_key]
}

pub fn encode_set_clipboard(sequence: u64, paste: bool, text: &str) -> Vec<u8> {
    let text = truncate_utf8(text, MAX_CLIPBOARD_BYTES);
    let mut out = Vec::with_capacity(14 + text.len());
    out.push(TYPE_SET_CLIPBOARD);
    out.extend_from_slice(&sequence.to_be_bytes());
    out.push(u8::from(paste));
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

/// UHID_CREATE: type, id (u16 BE), vendor id (u16 BE), product id
/// (u16 BE), name as tiny string (u8 length + UTF-8), report descriptor
/// size (u16 BE), descriptor bytes. Layout from upstream v5.0.1
/// `control_msg.c`; upstream sends vendor/product 0 and no name.
pub fn encode_uhid_create(id: u16, report_desc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + report_desc.len());
    out.push(TYPE_UHID_CREATE);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // vendor id
    out.extend_from_slice(&0u16.to_be_bytes()); // product id
    out.push(0); // empty name (tiny string length)
    out.extend_from_slice(&(report_desc.len() as u16).to_be_bytes());
    out.extend_from_slice(report_desc);
    out
}

/// UHID_INPUT: type, id (u16 BE), report size (u16 BE), report bytes.
pub fn encode_uhid_input(id: u16, report: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + report.len());
    out.push(TYPE_UHID_INPUT);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(report.len() as u16).to_be_bytes());
    out.extend_from_slice(report);
    out
}

/// UHID_DESTROY: type, id (u16 BE).
pub fn encode_uhid_destroy(id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(3);
    out.push(TYPE_UHID_DESTROY);
    out.extend_from_slice(&id.to_be_bytes());
    out
}

/// START_APP: type, package name as tiny string (u8 length + UTF-8,
/// max 255 bytes). Layout from upstream v5.0.1 `control_msg.c`.
pub fn encode_start_app(package: &str) -> Vec<u8> {
    let package = truncate_utf8(package, 255);
    let mut out = Vec::with_capacity(2 + package.len());
    out.push(TYPE_START_APP);
    out.push(package.len() as u8);
    out.extend_from_slice(package.as_bytes());
    out
}

/// A message from the device on the control socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceMessage {
    Clipboard(String),
    AckClipboard(u64),
    /// UHID output we do not use, parsed only to keep the stream in sync.
    UhidOutput {
        id: u16,
        data: Vec<u8>,
    },
}

const MAX_DEVICE_CLIPBOARD_BYTES: u32 = 262_139;

/// Read one device message, or `None` on clean EOF. Unknown types are a
/// protocol desync and therefore an error: there is no length prefix to
/// resynchronize with.
pub fn read_device_message(reader: &mut impl Read) -> Result<Option<DeviceMessage>> {
    let mut type_buf = [0u8; 1];
    match reader.read(&mut type_buf) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
            return read_device_message(reader);
        }
        Err(err) => return Err(err).context("could not read device message"),
    }

    match type_buf[0] {
        0 => {
            let len = read_u32_be(reader)?;
            if len > MAX_DEVICE_CLIPBOARD_BYTES {
                bail!("device clipboard too large: {len} bytes");
            }
            let mut buf = vec![0u8; len as usize];
            reader
                .read_exact(&mut buf)
                .context("truncated clipboard message")?;
            Ok(Some(DeviceMessage::Clipboard(
                String::from_utf8_lossy(&buf).into_owned(),
            )))
        }
        1 => {
            let mut buf = [0u8; 8];
            reader
                .read_exact(&mut buf)
                .context("truncated ack clipboard message")?;
            Ok(Some(DeviceMessage::AckClipboard(u64::from_be_bytes(buf))))
        }
        2 => {
            let mut header = [0u8; 4];
            reader
                .read_exact(&mut header)
                .context("truncated uhid output message")?;
            let id = u16::from_be_bytes(header[0..2].try_into().expect("2 bytes"));
            let len = u16::from_be_bytes(header[2..4].try_into().expect("2 bytes"));
            let mut data = vec![0u8; len as usize];
            reader
                .read_exact(&mut data)
                .context("truncated uhid output data")?;
            Ok(Some(DeviceMessage::UhidOutput { id, data }))
        }
        other => bail!("unknown device message type {other} (protocol desync)"),
    }
}

fn read_u32_be(reader: &mut impl Read) -> Result<u32> {
    let mut buf = [0u8; 4];
    reader
        .read_exact(&mut buf)
        .context("truncated device message")?;
    Ok(u32::from_be_bytes(buf))
}

/// Bounded queue between the UI thread and the control writer thread.
///
/// Input must never stall video, and a stuck control socket must not grow
/// memory. Mouse MOVE messages are coalesced: only the newest pending move
/// is kept, because intermediate positions are worthless by the time they
/// would be sent. Everything else (DOWN/UP, keys, text, clipboard) is
/// never dropped silently: if the queue is full of non-move messages, the
/// oldest move (if any) is evicted, otherwise the new message is rejected
/// and counted so the loss is visible in stats.
pub struct ControlQueue {
    inner: std::sync::Mutex<QueueInner>,
    ready: std::sync::Condvar,
}

struct QueueInner {
    messages: std::collections::VecDeque<QueuedMessage>,
    closed: bool,
    dropped_moves: u64,
    rejected: u64,
}

struct QueuedMessage {
    bytes: Vec<u8>,
    is_move: bool,
    /// UHID_CREATE / UHID_DESTROY: dropping one would desynchronize the
    /// virtual device state, so these bypass the capacity limit (there
    /// are at most two per device per session).
    undroppable: bool,
}

const QUEUE_CAPACITY: usize = 256;

impl Default for ControlQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlQueue {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(QueueInner {
                messages: std::collections::VecDeque::new(),
                closed: false,
                dropped_moves: 0,
                rejected: 0,
            }),
            ready: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue a message. `is_move` marks coalescible mouse-move updates.
    pub fn push(&self, bytes: Vec<u8>, is_move: bool) {
        let mut inner = self.lock();
        if inner.closed {
            inner.rejected += 1;
            return;
        }
        if is_move {
            // Replace a still-pending move in place: newest position wins,
            // ordering relative to DOWN/UP around it is preserved because a
            // pending move can only sit between its DOWN and its UP.
            if let Some(pending) = inner.messages.iter_mut().rev().find(|m| m.is_move) {
                pending.bytes = bytes;
                inner.dropped_moves += 1;
                return;
            }
        }
        if inner.messages.len() >= QUEUE_CAPACITY {
            if let Some(pos) = inner
                .messages
                .iter()
                .position(|m| m.is_move && !m.undroppable)
            {
                inner.messages.remove(pos);
                inner.dropped_moves += 1;
            } else {
                inner.rejected += 1;
                return;
            }
        }
        inner.messages.push_back(QueuedMessage {
            bytes,
            is_move,
            undroppable: false,
        });
        self.ready.notify_one();
    }

    /// Queue a message that must never be dropped (UHID_CREATE/DESTROY),
    /// mirroring upstream `sc_control_msg_is_droppable`.
    pub fn push_undroppable(&self, bytes: Vec<u8>) {
        let mut inner = self.lock();
        if inner.closed {
            inner.rejected += 1;
            return;
        }
        inner.messages.push_back(QueuedMessage {
            bytes,
            is_move: false,
            undroppable: true,
        });
        self.ready.notify_one();
    }

    /// Block until a message is available; `None` once closed and drained.
    pub fn pop(&self) -> Option<Vec<u8>> {
        let mut inner = self.lock();
        loop {
            if let Some(message) = inner.messages.pop_front() {
                return Some(message.bytes);
            }
            if inner.closed {
                return None;
            }
            inner = self
                .ready
                .wait(inner)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        self.ready.notify_all();
    }

    pub fn dropped_moves(&self) -> u64 {
        self.lock().dropped_moves
    }

    pub fn rejected(&self) -> u64 {
        self.lock().rejected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn touch_down_byte_exact() {
        let bytes = encode_touch(
            ACTION_DOWN,
            POINTER_ID_MOUSE,
            230,
            512,
            460,
            1024,
            1.0,
            1,
            1,
        );
        assert_eq!(
            bytes,
            vec![
                0x02, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0xe6,
                0x00, 0x00, 0x02, 0x00, 0x01, 0xcc, 0x04, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01,
                0x00, 0x00, 0x00, 0x01
            ]
        );
    }

    #[test]
    fn touch_move_and_up_byte_exact() {
        let mv = encode_touch(
            ACTION_MOVE,
            POINTER_ID_MOUSE,
            240,
            520,
            460,
            1024,
            1.0,
            0,
            1,
        );
        assert_eq!(
            mv,
            vec![
                0x02, 0x02, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0xf0,
                0x00, 0x00, 0x02, 0x08, 0x01, 0xcc, 0x04, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x01
            ]
        );
        let up = encode_touch(ACTION_UP, POINTER_ID_MOUSE, 240, 520, 460, 1024, 1.0, 1, 0);
        assert_eq!(up[1], ACTION_UP);
        assert_eq!(&up[24..28], &[0, 0, 0, 1]);
        assert_eq!(&up[28..32], &[0, 0, 0, 0]);
    }

    #[test]
    fn scroll_byte_exact_and_clamped() {
        let up = encode_scroll(230, 512, 460, 1024, 0.0, 1.0, 0);
        assert_eq!(
            up,
            vec![
                0x03, 0x00, 0x00, 0x00, 0xe6, 0x00, 0x00, 0x02, 0x00, 0x01, 0xcc, 0x04, 0x00, 0x00,
                0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00
            ]
        );
        let down = encode_scroll(230, 512, 460, 1024, 0.0, -1.0, 0);
        assert_eq!(&down[15..17], &[0xf8, 0x00]);
        assert_eq!(encode_scroll_value(100.0), 32767);
        assert_eq!(encode_scroll_value(-100.0), -32768);
        assert_eq!(encode_scroll_value(0.5), 1024);
    }

    #[test]
    fn keycode_byte_exact() {
        assert_eq!(
            encode_keycode(ACTION_DOWN, keycode::BACK, 0, 0),
            vec![0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_keycode(ACTION_UP, keycode::HOME, 0, 0),
            vec![0, 1, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(encode_key_press(keycode::BACK, 0).len(), 28);
    }

    #[test]
    fn text_and_clipboard_byte_exact() {
        assert_eq!(
            encode_text("Halo é😀"),
            vec![
                0x01, 0x00, 0x00, 0x00, 0x0b, b'H', b'a', b'l', b'o', b' ', 0xc3, 0xa9, 0xf0, 0x9f,
                0x98, 0x80
            ]
        );
        assert_eq!(encode_get_clipboard(1), vec![8, 1]);
        assert_eq!(
            encode_set_clipboard(1, true, "Halo"),
            vec![
                9, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 4, b'H', b'a', b'l', b'o'
            ]
        );
    }

    #[test]
    fn text_truncates_on_codepoint_boundary() {
        let long = "é".repeat(200); // 400 bytes
        let bytes = encode_text(&long);
        let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        assert_eq!(len, 300);
        assert!(std::str::from_utf8(&bytes[5..]).is_ok());
    }

    #[test]
    fn parses_device_messages() {
        let mut cursor = Cursor::new(vec![0, 0, 0, 0, 4, b'H', b'a', b'l', b'o']);
        assert_eq!(
            read_device_message(&mut cursor).unwrap(),
            Some(DeviceMessage::Clipboard("Halo".into()))
        );
        let mut cursor = Cursor::new(vec![1, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(
            read_device_message(&mut cursor).unwrap(),
            Some(DeviceMessage::AckClipboard(1))
        );
        let mut cursor = Cursor::new(vec![2, 0, 7, 0, 3, 1, 2, 3]);
        assert_eq!(
            read_device_message(&mut cursor).unwrap(),
            Some(DeviceMessage::UhidOutput {
                id: 7,
                data: vec![1, 2, 3]
            })
        );
        let mut cursor = Cursor::new(Vec::new());
        assert_eq!(read_device_message(&mut cursor).unwrap(), None);
        let mut cursor = Cursor::new(vec![99]);
        assert!(read_device_message(&mut cursor).is_err());
    }

    #[test]
    fn uhid_messages_byte_exact() {
        // CREATE keyboard (id 1): type 12, id, vendor 0, product 0,
        // empty name, descriptor size, descriptor.
        let desc = crate::uhid::KEYBOARD_REPORT_DESC;
        let bytes = encode_uhid_create(crate::uhid::HID_ID_KEYBOARD, desc);
        assert_eq!(bytes.len(), 10 + desc.len());
        assert_eq!(
            &bytes[..10],
            &[12, 0, 1, 0, 0, 0, 0, 0, 0, desc.len() as u8]
        );
        assert_eq!(&bytes[10..], desc);

        // CREATE mouse (id 2).
        let desc = crate::uhid::MOUSE_REPORT_DESC;
        let bytes = encode_uhid_create(crate::uhid::HID_ID_MOUSE, desc);
        assert_eq!(
            &bytes[..10],
            &[12, 0, 2, 0, 0, 0, 0, 0, 0, desc.len() as u8]
        );
        assert_eq!(&bytes[10..], desc);

        // INPUT: type 13, id, size, report.
        assert_eq!(
            encode_uhid_input(2, &[1, 5, 0xfc, 0, 0]),
            vec![13, 0, 2, 0, 5, 1, 5, 0xfc, 0, 0]
        );
        assert_eq!(
            encode_uhid_input(1, &[0x02, 0, 0x04, 0, 0, 0, 0, 0]),
            vec![13, 0, 1, 0, 8, 0x02, 0, 0x04, 0, 0, 0, 0, 0]
        );

        // DESTROY: type 14, id.
        assert_eq!(encode_uhid_destroy(1), vec![14, 0, 1]);
        assert_eq!(encode_uhid_destroy(2), vec![14, 0, 2]);

        // START_APP: type 16, tiny string.
        assert_eq!(
            encode_start_app("com.android.settings"),
            [vec![16, 20], b"com.android.settings".to_vec()].concat()
        );
    }

    #[test]
    fn queue_never_drops_undroppable() {
        let queue = ControlQueue::new();
        for i in 0..QUEUE_CAPACITY {
            queue.push(vec![i as u8], false);
        }
        queue.push_undroppable(vec![14, 0, 2]);
        assert_eq!(queue.rejected(), 0);
        for _ in 0..QUEUE_CAPACITY {
            queue.pop();
        }
        assert_eq!(queue.pop(), Some(vec![14, 0, 2]));
    }

    #[test]
    fn queue_coalesces_moves_but_keeps_down_up() {
        let queue = ControlQueue::new();
        queue.push(vec![1], false); // DOWN
        queue.push(vec![2], true); // MOVE a
        queue.push(vec![3], true); // MOVE b replaces a
        queue.push(vec![4], false); // UP
        assert_eq!(queue.dropped_moves(), 1);
        assert_eq!(queue.pop(), Some(vec![1]));
        assert_eq!(queue.pop(), Some(vec![3]));
        assert_eq!(queue.pop(), Some(vec![4]));
        queue.close();
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn queue_is_bounded_and_counts_rejections() {
        let queue = ControlQueue::new();
        for i in 0..(QUEUE_CAPACITY + 10) {
            queue.push(vec![i as u8], false);
        }
        assert_eq!(queue.rejected(), 10);
    }
}
