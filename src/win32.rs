//! Win32 window: input events, clipboard, and the GDI fallback presenter.
//!
//! The primary renderer is Direct3D 11 (see `d3d11.rs`); this module owns
//! the window itself, translates Win32 messages into `InputEvent`s for the
//! control pipeline, and can still present BGRA frames with GDI when the
//! GPU path is unavailable.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;

use crate::cursor::CURSOR_OUTLINE;
use crate::geometry::Rect;

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLORONCOLOR, DIB_RGB_COLORS, EndPaint,
    GetDC, InvalidateRect, PAINTSTRUCT, ReleaseDC, SRCCOPY, SetBrushOrgEx, SetDIBitsToDevice,
    SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::Graphics::Gdi::{
    BLACK_BRUSH, ClientToScreen, CreatePen, DeleteObject, FillRect, GetStockObject, PS_SOLID,
    Polygon, ScreenToClient, SelectObject, WHITE_BRUSH,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, IDC_ARROW,
    LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SPI_GETWORKAREA,
    SW_SHOW, SetCursorPos, ShowCursor, ShowWindow, SystemParametersInfoW, TranslateMessage,
    WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

// Window messages and mouse-key flags (stable Win32 values).
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_CHAR: u32 = 0x0102;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_INPUT: u32 = 0x00ff;
const WM_CAPTURECHANGED: u32 = 0x0215;
const MK_LBUTTON: usize = 0x0001;
const MK_RBUTTON: usize = 0x0002;
const MK_MBUTTON: usize = 0x0010;
const MK_XBUTTON1: usize = 0x0020;
const MK_XBUTTON2: usize = 0x0040;
const CF_UNICODETEXT: u32 = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// One input event from the window, in client coordinates. `buttons` is a
/// bitmask of currently-held mouse buttons (1=left, 2=right, 4=middle,
/// 8=X1, 16=X2) *after* the event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    MouseMove {
        x: i32,
        y: i32,
        buttons: u32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
        x: i32,
        y: i32,
        buttons: u32,
    },
    Wheel {
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        buttons: u32,
    },
    Key {
        vk: u16,
        down: bool,
        repeat: u16,
        extended: bool,
        /// PS/2 set-1 scancode (physical position), for UHID mapping.
        scancode: u8,
    },
    Char(char),
    FocusLost,
    /// Relative mouse motion from Raw Input (no acceleration, no
    /// clipping at the window edge). Only meaningful in UHID mouse mode.
    MouseRelative {
        dx: i32,
        dy: i32,
    },
    /// The system took mouse capture away (Alt+Tab, another window).
    CaptureLost,
}

static EVENTS: Mutex<VecDeque<InputEvent>> = Mutex::new(VecDeque::new());

fn push_event(event: InputEvent) {
    let mut queue = EVENTS.lock().unwrap_or_else(|p| p.into_inner());
    // Relative deltas must never be dropped or replaced (that would lose
    // motion); merge into a still-pending relative event by summing.
    if let InputEvent::MouseRelative { dx, dy } = event {
        if let Some(InputEvent::MouseRelative {
            dx: pending_dx,
            dy: pending_dy,
        }) = queue.back_mut()
        {
            *pending_dx = pending_dx.saturating_add(dx);
            *pending_dy = pending_dy.saturating_add(dy);
            return;
        }
    }
    // A flooded queue means the UI loop is stuck; drop mouse moves first,
    // they are the only events whose loss is harmless.
    if queue.len() >= 1024 {
        if matches!(event, InputEvent::MouseMove { .. }) {
            return;
        }
        if let Some(pos) = queue
            .iter()
            .position(|e| matches!(e, InputEvent::MouseMove { .. }))
        {
            queue.remove(pos);
        }
    }
    queue.push_back(event);
}

fn buttons_from_wparam(wparam: WPARAM) -> u32 {
    let mut buttons = 0;
    if wparam & MK_LBUTTON != 0 {
        buttons |= 1;
    }
    if wparam & MK_RBUTTON != 0 {
        buttons |= 2;
    }
    if wparam & MK_MBUTTON != 0 {
        buttons |= 4;
    }
    if wparam & MK_XBUTTON1 != 0 {
        buttons |= 8;
    }
    if wparam & MK_XBUTTON2 != 0 {
        buttons |= 16;
    }
    buttons
}

fn point_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xffff) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

struct Frame {
    bgra: Vec<u8>,
    width: i32,
    height: i32,
    rect: Rect,
}

/// The frame shown by the window procedure. Written by `present`, read by
/// `WM_PAINT`; both run on the same thread.
static FRAME: Mutex<Option<Frame>> = Mutex::new(None);

/// Synthetic cursor tip (window coordinates) drawn over the picture
/// in UHID mouse mode; `None` when not captured / overlay disabled.
/// Read by `paint_frame` so GDI repaints keep the cursor, and by the
/// idle redraw path in D3D11 mode.
static CURSOR_OVERLAY: Mutex<Option<(i32, i32)>> = Mutex::new(None);

pub struct Window {
    hwnd: HWND,
}

impl Window {
    pub fn new(title: &str, width: u32, height: u32) -> Result<Self> {
        let class_name = wide("RustdroidWindowClass");
        let title = wide(title);

        let (x, y, window_width, window_height) = fit_to_work_area(width, height);

        unsafe {
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: std::ptr::null_mut(),
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };

            if RegisterClassW(&class) == 0 {
                bail!("RegisterClassW failed (error {})", GetLastError());
            }

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                window_width,
                window_height,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );

            if hwnd.is_null() {
                bail!("CreateWindowExW failed (error {})", GetLastError());
            }

            ShowWindow(hwnd, SW_SHOW);

            // Raw Input for relative mouse motion (UHID mouse mode).
            // Legacy mouse messages keep flowing (no RIDEV_NOLEGACY):
            // buttons/wheel and the SDK inject mode still use them.
            // Registration failure only disables relative motion.
            let device = RAWINPUTDEVICE {
                usUsagePage: 0x01, // Generic Desktop
                usUsage: 0x02,     // Mouse
                dwFlags: 0,
                hwndTarget: hwnd,
            };
            if RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
                eprintln!(
                    "input: RegisterRawInputDevices failed (error {}); UHID mouse relative motion unavailable",
                    GetLastError()
                );
            }

            Ok(Self { hwnd })
        }
    }

    /// Current size of the drawing area, which is what frames are scaled to.
    pub fn client_size(&self) -> (u32, u32) {
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut rect) };
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        (width, height)
    }

    /// Store a new frame and paint it immediately.
    ///
    /// Painting directly with `GetDC` instead of `InvalidateRect` + waiting
    /// for `WM_PAINT` removes a message-queue round trip from the frame path;
    /// `WM_PAINT` still repaints the stored frame on expose/resize. Returns
    /// the previous frame's buffer so the caller can recycle the allocation.
    pub fn present(
        &mut self,
        bgra: Vec<u8>,
        width: u32,
        height: u32,
        rect: Rect,
    ) -> Option<Vec<u8>> {
        let previous = {
            let mut slot = FRAME
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.replace(Frame {
                bgra,
                width: width as i32,
                height: height as i32,
                rect,
            })
        };

        unsafe {
            let hdc = GetDC(self.hwnd);
            if !hdc.is_null() {
                paint_frame(hdc, self.hwnd);
                ReleaseDC(self.hwnd, hdc);
            }
        }
        previous.map(|frame| frame.bgra)
    }

    /// Process pending window messages. Returns `false` once the window closes.
    pub fn pump(&mut self) -> bool {
        unsafe {
            let mut message: MSG = std::mem::zeroed();
            while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if message.message == WM_QUIT {
                    return false;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        true
    }
}

impl Window {
    /// Raw HWND for the D3D11 swap chain.
    pub fn hwnd_raw(&self) -> *mut c_void {
        self.hwnd as *mut c_void
    }

    /// Capture the mouse for UHID relative mode: clip the PC cursor to
    /// the client area, hide it, and take Win32 capture. Releasing
    /// restores all three. Idempotent; the mapper decides when, the
    /// window procedure also releases on focus loss / capture change /
    /// destroy so the user can never be locked in.
    pub fn set_mouse_capture(&self, capture: bool) {
        unsafe { set_mouse_capture(self.hwnd, capture) }
    }

    /// Set/clear the synthetic cursor drawn over the picture.
    pub fn set_cursor_overlay(&self, pos: Option<(i32, i32)>) {
        *CURSOR_OVERLAY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = pos;
    }

    /// Draw the synthetic cursor right now, without a new frame.
    /// Used when the picture is static (no frame to present) but the
    /// mouse moved: in D3D11 mode this GDI drawing sits on top until
    /// the next Present redraws it in the shader pass; in GDI mode
    /// the stored frame is repainted first so the old cursor does
    /// not smear.
    pub fn draw_cursor_overlay_now(&self, gpu_mode: bool) {
        unsafe {
            let hdc = GetDC(self.hwnd);
            if hdc.is_null() {
                return;
            }
            if gpu_mode {
                if let Some((x, y)) = *CURSOR_OVERLAY
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                {
                    draw_cursor(hdc, x, y);
                }
            } else {
                paint_frame(hdc, self.hwnd);
            }
            ReleaseDC(self.hwnd, hdc);
        }
    }

    /// Drain pending input events (call after `pump`).
    pub fn drain_events(&mut self) -> Vec<InputEvent> {
        let mut queue = EVENTS.lock().unwrap_or_else(|p| p.into_inner());
        queue.drain(..).collect()
    }

    /// Current Windows clipboard text, if any.
    pub fn clipboard_text(&self) -> Option<String> {
        unsafe {
            if OpenClipboard(self.hwnd) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let text = if handle.is_null() {
                None
            } else {
                let ptr = GlobalLock(handle) as *const u16;
                if ptr.is_null() {
                    None
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 && len < 1_000_000 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    GlobalUnlock(handle);
                    Some(text)
                }
            };
            CloseClipboard();
            text
        }
    }

    /// Replace the Windows clipboard text. Best-effort: failures are
    /// reported as `false`, never fatal.
    pub fn set_clipboard_text(&self, text: &str) -> bool {
        unsafe {
            if OpenClipboard(self.hwnd) == 0 {
                return false;
            }
            EmptyClipboard();
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = wide.len() * 2;
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle.is_null() {
                CloseClipboard();
                return false;
            }
            let ptr = GlobalLock(handle) as *mut u16;
            if ptr.is_null() {
                CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(handle);
            let ok = !SetClipboardData(CF_UNICODETEXT, handle).is_null();
            CloseClipboard();
            ok
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

static MOUSE_CAPTURED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// See `Window::set_mouse_capture`. ShowCursor is counter-based, so the
/// state flag keeps show/hide balanced.
unsafe fn set_mouse_capture(hwnd: HWND, capture: bool) {
    use std::sync::atomic::Ordering;
    if capture {
        if MOUSE_CAPTURED.swap(true, Ordering::Relaxed) {
            return;
        }
        unsafe {
            let mut rect: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rect);
            let mut top_left = windows_sys::Win32::Foundation::POINT {
                x: rect.left,
                y: rect.top,
            };
            let mut bottom_right = windows_sys::Win32::Foundation::POINT {
                x: rect.right,
                y: rect.bottom,
            };
            ClientToScreen(hwnd, &mut top_left);
            ClientToScreen(hwnd, &mut bottom_right);
            let clip = RECT {
                left: top_left.x,
                top: top_left.y,
                right: bottom_right.x,
                bottom: bottom_right.y,
            };
            ClipCursor(&clip);
            // Park the hidden cursor in the middle so legacy absolute
            // messages stay inside the picture.
            SetCursorPos((clip.left + clip.right) / 2, (clip.top + clip.bottom) / 2);
            ShowCursor(0);
            SetCapture(hwnd);
        }
    } else {
        if !MOUSE_CAPTURED.swap(false, Ordering::Relaxed) {
            return;
        }
        unsafe {
            ClipCursor(std::ptr::null());
            ShowCursor(1);
            ReleaseCapture();
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_MOUSEMOVE => {
            let (x, y) = point_from_lparam(lparam);
            push_event(InputEvent::MouseMove {
                x,
                y,
                buttons: buttons_from_wparam(wparam),
            });
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
            let (x, y) = point_from_lparam(lparam);
            let button = match message {
                WM_LBUTTONDOWN => MouseButton::Left,
                WM_RBUTTONDOWN => MouseButton::Right,
                WM_MBUTTONDOWN => MouseButton::Middle,
                _ if (wparam >> 16) & 0xffff == 1 => MouseButton::X1,
                _ => MouseButton::X2,
            };
            if !MOUSE_CAPTURED.load(std::sync::atomic::Ordering::Relaxed) {
                unsafe { SetCapture(hwnd) };
            }
            push_event(InputEvent::MouseButton {
                button,
                down: true,
                x,
                y,
                buttons: buttons_from_wparam(wparam),
            });
            0
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
            let (x, y) = point_from_lparam(lparam);
            let button = match message {
                WM_LBUTTONUP => MouseButton::Left,
                WM_RBUTTONUP => MouseButton::Right,
                WM_MBUTTONUP => MouseButton::Middle,
                _ if (wparam >> 16) & 0xffff == 1 => MouseButton::X1,
                _ => MouseButton::X2,
            };
            let buttons = buttons_from_wparam(wparam);
            // In UHID capture mode capture is held until explicitly
            // released (Ctrl+Alt / focus loss), not per click.
            if buttons == 0 && !MOUSE_CAPTURED.load(std::sync::atomic::Ordering::Relaxed) {
                unsafe { ReleaseCapture() };
            }
            push_event(InputEvent::MouseButton {
                button,
                down: false,
                x,
                y,
                buttons,
            });
            0
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            // Wheel coordinates are screen coordinates, unlike other mouse
            // messages.
            let (mut x, mut y) = point_from_lparam(lparam);
            let mut point = windows_sys::Win32::Foundation::POINT { x, y };
            unsafe { ScreenToClient(hwnd, &mut point) };
            x = point.x;
            y = point.y;
            let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as i32;
            let (delta_x, delta_y) = if message == WM_MOUSEHWHEEL {
                (delta, 0)
            } else {
                (0, delta)
            };
            push_event(InputEvent::Wheel {
                x,
                y,
                delta_x,
                delta_y,
                buttons: buttons_from_wparam(wparam & 0xffff),
            });
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            push_event(InputEvent::Key {
                vk: (wparam & 0xffff) as u16,
                down: matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN),
                repeat: (lparam & 0xffff) as u16,
                extended: lparam & (1 << 24) != 0,
                scancode: ((lparam >> 16) & 0xff) as u8,
            });
            // Let Alt+F4 etc. keep working through the default procedure.
            if message == WM_SYSKEYDOWN || message == WM_SYSKEYUP {
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            } else {
                0
            }
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam as u32) {
                if !ch.is_control() {
                    push_event(InputEvent::Char(ch));
                }
            }
            0
        }
        WM_INPUT => {
            // Relative motion for UHID mouse mode. Absolute devices
            // (RDP, some tablets) are ignored: their coordinates are
            // not deltas and would teleport the Android pointer.
            unsafe {
                let mut buffer = [0u8; 64];
                let mut size = buffer.len() as u32;
                let copied = GetRawInputData(
                    lparam as *mut c_void,
                    RID_INPUT,
                    buffer.as_mut_ptr() as *mut c_void,
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                );
                if copied != u32::MAX && (copied as usize) >= size_of::<RAWINPUT>() {
                    let raw = &*(buffer.as_ptr() as *const RAWINPUT);
                    if raw.header.dwType == RIM_TYPEMOUSE {
                        let mouse = raw.data.mouse;
                        if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0
                            && (mouse.lLastX != 0 || mouse.lLastY != 0)
                        {
                            push_event(InputEvent::MouseRelative {
                                dx: mouse.lLastX,
                                dy: mouse.lLastY,
                            });
                        }
                    }
                }
            }
            0
        }
        WM_CAPTURECHANGED => {
            // Another window took capture (Alt+Tab etc.): restore the
            // PC cursor immediately, tell the mapper to release UHID
            // buttons. Note our own ReleaseCapture also lands here;
            // set_mouse_capture is idempotent and CaptureLost with no
            // capture is a no-op in the mapper.
            // lparam is the window gaining capture; ignore our own.
            if lparam != hwnd as LPARAM && MOUSE_CAPTURED.load(std::sync::atomic::Ordering::Relaxed)
            {
                unsafe { set_mouse_capture(hwnd, false) };
                push_event(InputEvent::CaptureLost);
            }
            0
        }
        WM_KILLFOCUS => {
            unsafe { set_mouse_capture(hwnd, false) };
            push_event(InputEvent::FocusLost);
            0
        }
        WM_PAINT => {
            unsafe { paint(hwnd) };
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
            0
        }
        WM_DESTROY => {
            unsafe {
                set_mouse_capture(hwnd, false);
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut paint_struct: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    let hdc = unsafe { BeginPaint(hwnd, &mut paint_struct) };
    unsafe { paint_frame(hdc, hwnd) };
    unsafe { EndPaint(hwnd, &paint_struct) };
}

/// Blit the stored frame to `hdc`, covering the whole client area.
///
/// Frames arrive already scaled to the client size, so the common case is a
/// 1:1 `SetDIBitsToDevice` copy; `StretchDIBits` is only the fallback for a
/// size mismatch (e.g. mid-resize). This is still a CPU blit through GDI --
/// there is no GPU texture path in this renderer, which is the main reason
/// the source size is capped by default (see `--max-size`).
unsafe fn paint_frame(hdc: windows_sys::Win32::Graphics::Gdi::HDC, hwnd: HWND) {
    let mut client: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut client) };
    let target_width = client.right - client.left;
    let target_height = client.bottom - client.top;
    if target_width <= 0 || target_height <= 0 {
        return;
    }

    let frame = FRAME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(frame) = frame.as_ref() else {
        // No GDI frame stored (D3D11 mode expose): at least keep the
        // synthetic cursor visible until the next Present.
        if let Some((x, y)) = *CURSOR_OVERLAY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            unsafe { draw_cursor(hdc, x, y) };
        }
        return;
    };

    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: frame.width,
            // Negative height: top-down rows, matching decoded output.
            biHeight: -frame.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };

    unsafe {
        // Black letterbox bars around the picture.
        let brush = GetStockObject(BLACK_BRUSH);
        FillRect(hdc, &client, brush);
        let rect = frame.rect;
        if frame.width == rect.width as i32 && frame.height == rect.height as i32 {
            SetDIBitsToDevice(
                hdc,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                0,
                0,
                0,
                frame.height as u32,
                frame.bgra.as_ptr() as *const c_void,
                &info,
                DIB_RGB_COLORS,
            );
        } else {
            SetStretchBltMode(hdc, COLORONCOLOR);
            SetBrushOrgEx(hdc, 0, 0, std::ptr::null_mut());
            StretchDIBits(
                hdc,
                rect.x,
                rect.y,
                rect.width as i32,
                rect.height as i32,
                0,
                0,
                frame.width,
                frame.height,
                frame.bgra.as_ptr() as *const c_void,
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
        if let Some((x, y)) = *CURSOR_OVERLAY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            draw_cursor(hdc, x, y);
        }
    }
}

/// Draw the synthetic arrow with its tip at (`x`, `y`): black outline
/// pass scaled up about the tip, then the white fill. Same triangle
/// list as the D3D11 pass so both renderers show the same cursor.
unsafe fn draw_cursor(hdc: windows_sys::Win32::Graphics::Gdi::HDC, x: i32, y: i32) {
    unsafe {
        for (scale, brush_id) in [(1.3f32, BLACK_BRUSH), (1.0f32, WHITE_BRUSH)] {
            let pen = CreatePen(PS_SOLID, 1, if scale > 1.0 { 0 } else { 0x00ff_ffff });
            let brush = GetStockObject(brush_id);
            let old_pen = SelectObject(hdc, pen);
            let old_brush = SelectObject(hdc, brush);
            let points: Vec<windows_sys::Win32::Foundation::POINT> = CURSOR_OUTLINE
                .iter()
                .map(|(px, py)| windows_sys::Win32::Foundation::POINT {
                    x: x + (px * scale).round() as i32,
                    y: y + (py * scale).round() as i32,
                })
                .collect();
            Polygon(hdc, points.as_ptr(), points.len() as i32);
            SelectObject(hdc, old_pen);
            SelectObject(hdc, old_brush);
            DeleteObject(pen);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Usable desktop area, excluding the taskbar.
fn work_area() -> RECT {
    let mut area: RECT = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut RECT as *mut c_void, 0)
    };

    if ok == 0 || area.right <= area.left || area.bottom <= area.top {
        RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        }
    } else {
        area
    }
}

/// Shrink the requested window so it fits on screen, then center it.
///
/// The requested size is the phone aspect ratio; on a 1366x768 laptop a
/// 432x960 window would slide under the taskbar, so the client height is what
/// gets clamped.
fn fit_to_work_area(width: u32, height: u32) -> (i32, i32, i32, i32) {
    let area = work_area();
    let area_width = area.right - area.left;
    let area_height = area.bottom - area.top;

    // Leave room for the title bar, borders, and a small margin.
    let available_width = area_width - 48;
    let available_height = area_height - 88;

    let mut window_width = width as i32;
    let mut window_height = height as i32;

    if window_width > available_width || window_height > available_height {
        let scale = (available_width as f32 / window_width as f32)
            .min(available_height as f32 / window_height as f32);
        window_width = (window_width as f32 * scale).max(96.0) as i32;
        window_height = (window_height as f32 * scale).max(96.0) as i32;
    }

    let x = area.left + (area_width - window_width) / 2;
    let y = area.top + (area_height - window_height) / 2;

    (x, y, window_width, window_height)
}
