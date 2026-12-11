//! A separate top-level page for one comment image. The sidebar keeps small
//! square thumbnails; clicking one opens this window with the full-resolution
//! image (and GIF animation) so the player stays untouched underneath.

use std::ffi::c_void;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HBRUSH, HGDIOBJ,
    InvalidateRect, SetStretchBltMode, StretchDIBits, UpdateWindow, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, KillTimer, LoadCursorW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, CS_DBLCLKS, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, MSG, SM_CXSCREEN,
    SM_CYSCREEN, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOW, WM_CLOSE, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCDESTROY, WM_PAINT, WM_SIZE, WM_TIMER, WNDCLASSW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

use crate::overlay::MediaImageData;

struct ViewerState {
    image: MediaImageData,
    frame: usize,
    zoom: f32,
    offset: (f32, f32),
    dragging: bool,
    last: (f32, f32),
    bgra: Vec<u8>,
    bgra_frame: usize,
    brush: HBRUSH,
}

impl ViewerState {
    fn new(image: MediaImageData) -> Self {
        Self {
            image,
            frame: 0,
            zoom: 1.0,
            offset: (0.0, 0.0),
            dragging: false,
            last: (0.0, 0.0),
            bgra: Vec::new(),
            bgra_frame: usize::MAX,
            brush: unsafe { CreateSolidBrush(COLORREF(0x00141618)) },
        }
    }

    fn frame_delay(&self) -> Duration {
        self.image
            .frames
            .get(self.frame)
            .map(|frame| Duration::from_millis(frame.delay_ms.clamp(30, 1000) as u64))
            .unwrap_or(Duration::from_millis(100))
    }

    fn prepare_bgra(&mut self) {
        if self.bgra_frame == self.frame && !self.bgra.is_empty() {
            return;
        }
        let Some(frame) = self.image.frames.get(self.frame) else {
            self.bgra.clear();
            return;
        };
        let width = self.image.width.max(1) as usize;
        let height = self.image.height.max(1) as usize;
        let count = width * height;
        self.bgra.resize(count * 4, 0);
        let background = [16u16, 20, 22];
        for (index, pixel) in frame.rgba.chunks_exact(4).take(count).enumerate() {
            let alpha = pixel[3] as u16;
            let inverse = 255 - alpha;
            let base = index * 4;
            for channel in 0..3 {
                let value = (pixel[2 - channel] as u16 * alpha + background[channel] * inverse) / 255;
                self.bgra[base + channel] = value as u8;
            }
            self.bgra[base + 3] = 255;
        }
        self.bgra_frame = self.frame;
    }
}

pub fn open(owner: HWND, image: MediaImageData, title: String) {
    let owner_raw = owner.0 as isize;
    let _ = std::thread::Builder::new()
        .name("comment-image-page".into())
        .spawn(move || unsafe {
            if let Err(error) = run(HWND(owner_raw as *mut c_void), image, &title) {
                crate::log::line(&format!("comment image page failed err={error:#}"));
            }
        });
}

unsafe fn run(owner: HWND, image: MediaImageData, title: &str) -> anyhow::Result<()> {
    let instance = GetModuleHandleW(None)?;
    let class = windows::core::w!("O11A1CommentImage");
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if REGISTERED.get().is_none() {
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance.into(),
            hIcon: Default::default(),
            hCursor: cursor,
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class,
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            let error = windows::core::Error::from_thread();
            if error.code().0 as u32 != 0x8007_0582 {
                return Err(error.into());
            }
        }
        let _ = REGISTERED.set(());
    }
    let width = 980;
    let height = 760;
    let screen_w = GetSystemMetrics(SM_CXSCREEN).max(width);
    let screen_h = GetSystemMetrics(SM_CYSCREEN).max(height);
    let title_wide: Vec<u16> = format!("{title} · 滚轮缩放 / 拖动 / Esc 关闭\0")
        .encode_utf16()
        .collect();
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        class,
        PCWSTR(title_wide.as_ptr()),
        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
        (screen_w - width) / 2,
        (screen_h - height) / 2,
        width,
        height,
        None,
        None,
        Some(instance.into()),
        None,
    )?;
    if hwnd.0.is_null() {
        anyhow::bail!("CreateWindowExW returned null");
    }
    let state = Box::new(ViewerState::new(image));
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
    let delay = {
        let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ViewerState);
        if state.image.frames.len() > 1 {
            state.frame_delay().as_millis().clamp(30, 1000) as u32
        } else {
            0
        }
    };
    if delay > 0 {
        SetTimer(Some(hwnd), 1, delay, None);
    }
    let _ = owner;
    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = UpdateWindow(hwnd);
    let _ = SetForegroundWindow(hwnd);
    let mut message = MSG::default();
    while GetMessageW(&mut message, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    Ok(())
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ViewerState;
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            if pointer.is_null() {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            }
            let state = &mut *pointer;
            state.prepare_bgra();
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut client = windows::Win32::Foundation::RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: client.right,
                bottom: client.bottom,
            };
            let _ = FillRect(hdc, &rect, state.brush);
            if !state.bgra.is_empty() {
                let image_w = state.image.width.max(1);
                let image_h = state.image.height.max(1);
                let fit = ((client.right as f32 - 32.0) / image_w as f32)
                    .min((client.bottom as f32 - 72.0) / image_h as f32)
                    .max(0.01);
                let scale = fit * state.zoom.clamp(0.4, 8.0);
                let width = image_w as f32 * scale;
                let height = image_h as f32 * scale;
                let left = (client.right as f32 - width) * 0.5 + state.offset.0;
                let top = (client.bottom as f32 - height) * 0.5 + state.offset.1;
                let mut info: BITMAPINFO = std::mem::zeroed();
                info.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: image_w as i32,
                    biHeight: -(image_h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0 as u32,
                    ..Default::default()
                };
                let _ = SetStretchBltMode(hdc, HALFTONE);
                let _ = StretchDIBits(
                    hdc,
                    left.round() as i32,
                    top.round() as i32,
                    width.round() as i32,
                    height.round() as i32,
                    0,
                    0,
                    image_w as i32,
                    image_h as i32,
                    Some(state.bgra.as_ptr() as *const c_void),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            }
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        WM_TIMER => {
            if !pointer.is_null() {
                let state = &mut *pointer;
                if state.image.frames.len() > 1 {
                    state.frame = (state.frame + 1) % state.image.frames.len();
                    state.bgra_frame = usize::MAX;
                    let delay = state.frame_delay().as_millis().clamp(30, 1000) as u32;
                    SetTimer(Some(hwnd), 1, delay, None);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if !pointer.is_null() {
                let state = &mut *pointer;
                let delta = ((wparam.0 >> 16) & 0xffff) as i16;
                let factor = if delta > 0 { 1.12 } else { 0.89 };
                state.zoom = (state.zoom * factor).clamp(0.4, 8.0);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if !pointer.is_null() {
                let state = &mut *pointer;
                state.dragging = true;
                state.last = (
                    (lparam.0 & 0xffff) as i16 as f32,
                    ((lparam.0 >> 16) & 0xffff) as i16 as f32,
                );
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !pointer.is_null() {
                let state = &mut *pointer;
                if state.dragging {
                    let x = (lparam.0 & 0xffff) as i16 as f32;
                    let y = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
                    state.offset.0 += x - state.last.0;
                    state.offset.1 += y - state.last.1;
                    state.last = (x, y);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if !pointer.is_null() {
                (*pointer).dragging = false;
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u32 == VK_ESCAPE.0 as u32 {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            if !pointer.is_null() {
                let state = Box::from_raw(pointer);
                let _ = DeleteObject(HGDIOBJ(state.brush.0));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
