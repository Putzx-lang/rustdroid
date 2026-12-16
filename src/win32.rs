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
    BeginPaint, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, EndPaint, InvalidateRect,
    PAINTSTRUCT, SRCCOPY, StretchDIBits,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, MSG, PM_REMOVE, PeekMessageW,
    PostQuitMessage, RegisterClassW, SW_SHOW, ShowWindow, TranslateMessage, WM_DESTROY,
    WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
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
    width: u32,
    height: u32,
}

impl Window {
    pub fn new(title: &str, width: u32, height: u32) -> Result<Self> {
        let class_name = wide("RustdroidWindowClass");
        let title = wide(title);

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
                64,
                64,
                width as i32,
                height as i32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );

            if hwnd.is_null() {
                bail!("CreateWindowExW failed (error {})", GetLastError());
            }

            ShowWindow(hwnd, SW_SHOW);

            Ok(Self {
                hwnd,
                width,
                height,
            })
        }
    }

    /// Store a new frame and repaint. Returns `false` once the window closes.
    pub fn present(&mut self, bgra: Vec<u8>, width: u32, height: u32) -> bool {
        {
            let mut slot = FRAME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(Frame {
                bgra,
                width: width as i32,
                height: height as i32,
            });
        }

        self.width = width;
        self.height = height;

        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
        self.pump()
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

    let mut client: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut client) };
    let target_width = client.right - client.left;
    let target_height = client.bottom - client.top;

    let frame = FRAME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(frame) = frame.as_ref() {
        if target_width > 0 && target_height > 0 {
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

    drop(frame);
    unsafe { EndPaint(hwnd, &paint_struct) };
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
