//! Minimal Win32 window that presents decoded BGRA frames with GDI.
//!
//! SDL3 is not required for milestone 2: one window plus `StretchDIBits` is
//! enough to prove the decode path end to end. Input/gamepad support comes
//! later, on top of this same surface.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLORONCOLOR, DIB_RGB_COLORS, EndPaint,
    GetDC, InvalidateRect, PAINTSTRUCT, ReleaseDC, SRCCOPY, SetBrushOrgEx, SetDIBitsToDevice,
    SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, MSG, PM_REMOVE, PeekMessageW,
    PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_SHOW, ShowWindow, SystemParametersInfoW,
    TranslateMessage, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

struct Frame {
    bgra: Vec<u8>,
    width: i32,
    height: i32,
}

/// The frame shown by the window procedure. Written by `present`, read by
/// `WM_PAINT`; both run on the same thread.
static FRAME: Mutex<Option<Frame>> = Mutex::new(None);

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
                hCursor: std::ptr::null_mut(),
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
    pub fn present(&mut self, bgra: Vec<u8>, width: u32, height: u32) -> Option<Vec<u8>> {
        let previous = {
            let mut slot = FRAME
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.replace(Frame {
                bgra,
                width: width as i32,
                height: height as i32,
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

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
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
            unsafe { PostQuitMessage(0) };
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
        if frame.width == target_width && frame.height == target_height {
            SetDIBitsToDevice(
                hdc,
                0,
                0,
                target_width as u32,
                target_height as u32,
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
                0,
                0,
                target_width,
                target_height,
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
