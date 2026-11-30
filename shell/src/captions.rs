//! Taking a tiled window's title bar and giving it back: the tiling is
//! where a tile is, so there's nothing to drag, and Super+Q closes it.
//! desktop.rs decides which windows (`sync_captions`).

use std::ffi::c_void;

use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetPropW, GetWindowLongPtrW, IsHungAppWindow, RemovePropW, SWP_ASYNCWINDOWPOS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetPropW, SetWindowLongPtrW, SetWindowPos, WINDOW_EX_STYLE,
    WINDOW_STYLE, WS_CAPTION, WS_DLGFRAME, WS_THICKFRAME,
};
use windows::core::{PCWSTR, w};

use crate::log;

/// Marks a window whose title bar the shell took, on the window itself, so
/// a shell that crashed can give it back when it starts again.
const CAPTIONLESS: PCWSTR = w!("defenestrate.captionless");
/// What a tiled window loses. The sizing border goes with the caption:
/// without a caption, Windows 11 paints the top sizing border as a white
/// strip across the window.
const TITLE_BAR: u32 = WS_CAPTION.0 | WS_THICKFRAME.0;

/// True if `w` had a system title bar and now hasn't. Windows that draw
/// their own in the client area (Firefox, Chromium, Electron) keep it:
/// styles can't take that away, so they're left alone.
pub fn strip(w: HWND) -> bool {
    unsafe {
        if !GetPropW(w, CAPTIONLESS).is_invalid() || draws_own_title_bar(w) {
            return false;
        }
        let style = GetWindowLongPtrW(w, GWL_STYLE) as u32;
        // Changing another process's window's style waits on its thread.
        // A window without a sizing border keeps its title bar: League's
        // game (windowed) sizes its window by its own frame maths, so with
        // the caption gone it took a border's worth off on every move and
        // shrank 10x10 per re-tile, rendering 2560x1440 into an ever smaller
        // client (saturn 2026-11-30); before edcbaf6 kept the client, its
        // client grew under it instead (2026-11-26, -28). `place` puts such
        // a window by its client area, so the title bar hangs off its tile.
        if style & WS_CAPTION.0 != WS_CAPTION.0 || style & WS_THICKFRAME.0 == 0 || IsHungAppWindow(w).as_bool() {
            return false;
        }
        // What's taken is kept on the window, so exactly that comes back.
        let taken = style & TITLE_BAR;
        if SetPropW(w, CAPTIONLESS, Some(HANDLE(taken as usize as *mut c_void))).is_err() {
            log(&format!("couldn't mark {w:?} as captionless; leaving its title bar"));
            return false;
        }
        SetWindowLongPtrW(w, GWL_STYLE, (style & !taken) as isize);
        frame_changed(w);
        true
    }
}

/// Gives `w` back the title bar the shell took, if it took one: true if so.
pub fn restore(w: HWND) -> bool {
    unsafe {
        let taken = GetPropW(w, CAPTIONLESS).0 as usize as u32 & TITLE_BAR;
        if RemovePropW(w, CAPTIONLESS).is_err() {
            return false;
        }
        // Shells from before kept a plain 1 here, having taken both.
        let taken = if taken == 0 { TITLE_BAR } else { taken };
        let style = GetWindowLongPtrW(w, GWL_STYLE) as u32 | taken;
        let client = (style & WS_THICKFRAME.0 == 0).then(|| client_on_screen(w)).flatten();
        SetWindowLongPtrW(w, GWL_STYLE, style as isize);
        // A fixed-size window stripped by a shell from before (edcbaf6..)
    // gets its frame back outwards around its client area, which is what
    // it renders at.
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(w, GWL_EXSTYLE) as u32);
        let outer = client.and_then(|mut r| {
            AdjustWindowRectExForDpi(&mut r, WINDOW_STYLE(style), false, ex, GetDpiForWindow(w)).is_ok().then_some(r)
        });
        match outer {
            Some(r) => frame_changed_to(w, r),
            None => frame_changed(w),
        }
        true
    }
}

/// Whether `w` can't be resized by its app's own style (no sizing border).
/// The tiling only moves such a window, at its own size: like a game whose
/// client area grew, one resized from outside isn't something it expects.
pub fn fixed_size(w: HWND) -> bool {
    own_style(w) & WS_THICKFRAME.0 == 0
}

/// Whether `w` has a frame now, and with it invisible borders outside what
/// you see. Without one, its window rect is what you see; DWM's frame
/// bounds can still have the borders for a moment after `strip`.
pub fn has_frame(w: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(w, GWL_STYLE) } as u32;
    style & (WS_DLGFRAME.0 | WS_THICKFRAME.0) != 0
}

/// `w`'s client area, on screen.
pub fn client_on_screen(w: HWND) -> Option<RECT> {
    unsafe {
        let mut client = RECT::default();
        let mut origin = POINT::default();
        if GetClientRect(w, &mut client).is_err() || !ClientToScreen(w, &mut origin).as_bool() {
            return None;
        }
        Some(RECT { left: origin.x, top: origin.y, right: origin.x + client.right, bottom: origin.y + client.bottom })
    }
}

/// `w`'s style as its app has it: what the shell took put back, so taking
/// the title bar doesn't read as the app changing its style (classify::Fit).
pub fn own_style(w: HWND) -> u32 {
    unsafe {
        let style = GetWindowLongPtrW(w, GWL_STYLE) as u32;
        let marked = GetPropW(w, CAPTIONLESS);
        if marked.is_invalid() {
            return style;
        }
        let taken = marked.0 as usize as u32 & TITLE_BAR;
        style | if taken == 0 { TITLE_BAR } else { taken }
    }
}

fn frame_changed(w: HWND) {
    let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    unsafe {
        let _ = SetWindowPos(w, None, 0, 0, 0, 0, flags);
    }
}

fn frame_changed_to(w: HWND, r: RECT) {
    let flags = SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    unsafe {
        let _ = SetWindowPos(w, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
    }
}

/// A window whose client area reaches the top of its visible frame has no
/// system title bar to take: it draws its own.
fn draws_own_title_bar(w: HWND) -> bool {
    unsafe {
        let mut visible = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        if DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut visible).cast(), size_of::<RECT>() as u32).is_err()
            || GetClientRect(w, &mut client).is_err()
            || !ClientToScreen(w, &mut origin).as_bool()
        {
            return false;
        }
        origin.y <= visible.top + 1
    }
}
