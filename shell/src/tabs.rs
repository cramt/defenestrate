//! The tab bars of stacks. Wm says which there are and where
//! (`Wm::bars`); this makes a window for each, draws it and takes its
//! clicks. Nothing is drawn into the apps: the tab in front is an ordinary
//! tile under its bar, and the others are hidden.
//!
//! A bar is like a panel: not topmost, kept at the bottom of the z-order
//! and never activated, so dialogs and floating windows go over it. The
//! strip it's in belongs to no tile, so nothing else covers it, except a
//! window that won't take its tile's size.
//!
//! A click brings a tab to the front. Dragging one further than Windows'
//! own drag threshold pulls it out of its stack, and from there it's a
//! Super+drag (desktop::drag_tab). Super+drag anywhere on the bar takes the
//! whole stack.

use std::cell::RefCell;

use cosmic_tree::StackId;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, DT_CENTER, InvalidateRect, SelectObject, SetTextColor};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, HWND_BOTTOM, IDC_ARROW, LoadCursorW, MA_NOACTIVATE, RegisterClassW,
    SM_CXDRAG, SM_CYDRAG, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, WM_CAPTURECHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

use crate::bar;
use crate::geometry::{Point, Rect};
use crate::popup::{BACKGROUND, DIM, FOREGROUND, SELECTED, colour, fill, font, paint_at_once, text, win};
use crate::wm::{Lit, TabBar};
use crate::{desktop, log, scaled_at, settings};

/// Space either side of a title, and the line under the focused tab, in
/// pixels at 100% scale.
const PAD: i32 = 8;
const LINE: i32 = 2;

struct Bar {
    window: HWND,
    of: TabBar<HWND>,
    /// The tabs' titles as drawn last.
    titles: Vec<String>,
    /// The tab the button went down on, and where on screen.
    pressed: Option<(HWND, Point)>,
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
}

/// Shows exactly these bars. With `linger`, ones that are no longer wanted
/// stay for now: an animation is drawing them on their way out.
pub fn sync(want: Vec<TabBar<HWND>>, linger: bool) {
    let mut old = BARS.take();
    let mut bars = Vec::new();
    let mut moved = Vec::new();
    let mut stale = Vec::new();
    for of in want {
        let titles: Vec<String> = of.tabs.iter().map(|&w| desktop::window_text(w)).collect();
        let bar = match old.iter().position(|b| b.of.stack == of.stack).map(|i| old.swap_remove(i)) {
            Some(b) => {
                if b.of.at != of.at {
                    moved.push((b.window, of.at));
                }
                if b.of != of || b.titles != titles {
                    stale.push(b.window);
                }
                Bar { of, titles, ..b }
            }
            None => match create() {
                Ok(window) => {
                    moved.push((window, of.at));
                    Bar { window, of, titles, pressed: None }
                }
                Err(e) => {
                    log(&format!("creating a tab bar failed: {e}"));
                    continue;
                }
            },
        };
        bars.push(bar);
    }
    let gone = if linger { Vec::new() } else { std::mem::take(&mut old) };
    bars.extend(old);
    BARS.set(bars);
    // With nothing borrowed: these send messages to `wndproc`.
    unsafe {
        for (window, at) in moved {
            let _ = SetWindowPos(window, Some(HWND_BOTTOM), at.left, at.top, at.width(), at.height(), SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        for window in stale {
            let _ = InvalidateRect(Some(window), None, false);
        }
        for b in gone {
            let _ = DestroyWindow(b.window);
        }
    }
}

/// The bar of that stack, for the animation to draw.
pub fn window(stack: StackId) -> Option<HWND> {
    BARS.with_borrow(|bars| bars.iter().find(|b| b.of.stack == stack).map(|b| b.window))
}

/// The tab in front, if `window` is a bar.
pub fn front(window: HWND) -> Option<HWND> {
    BARS.with_borrow(|bars| bars.iter().find(|b| b.window == window).map(|b| b.of.active))
}

/// Whether there are any, which then need their windows' titles watched.
pub fn any() -> bool {
    BARS.with_borrow(|bars| !bars.is_empty())
}

/// `w`'s title changed.
pub fn retitled(w: HWND) {
    let changed: Vec<HWND> = BARS.with_borrow_mut(|bars| {
        bars.iter_mut()
            .filter_map(|b| {
                let i = b.of.tabs.iter().position(|&t| t == w)?;
                let title = desktop::window_text(w);
                (std::mem::replace(&mut b.titles[i], title) != b.titles[i]).then_some(b.window)
            })
            .collect()
    });
    for window in changed {
        unsafe {
            let _ = InvalidateRect(Some(window), None, false);
        }
    }
}

fn create() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("DefenestrateTabs");
        // Registering it again fails harmlessly.
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, class, w!("defenestrate tabs"), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance), None)
    }
}

/// Where each tab goes in the bar: an equal share.
fn cells(client: Rect, tabs: usize) -> Vec<Rect> {
    bar::split(client, true, tabs, client.width())
}

fn paint(window: HWND) {
    paint_at_once(window, |hdc, client| {
        BARS.with_borrow(|bars| {
            let Some(b) = bars.iter().find(|b| b.window == window) else { return };
            // The active hint's colour; without a hint, COSMIC's accent.
            let accent = colour(settings::get().active_hint.or(settings::Settings::default().active_hint).map_or([0xFF; 3], |h| h.colour));
            let (pad, line) = (scaled_at(PAD, b.of.dpi), scaled_at(LINE, b.of.dpi));
            unsafe { SelectObject(hdc, font(b.of.dpi).into()) };
            let selected = b.of.lit == Lit::Selected;
            fill(hdc, client, if selected { accent } else { BACKGROUND });
            for ((&tab, title), cell) in b.of.tabs.iter().zip(&b.titles).zip(cells(client, b.of.tabs.len())) {
                let active = tab == b.of.active;
                if active && !selected {
                    fill(hdc, cell, SELECTED);
                }
                if active && b.of.lit == Lit::Focused {
                    fill(hdc, Rect { top: cell.bottom - line, ..cell }, accent);
                }
                let ink = match (selected, active) {
                    (true, _) => BACKGROUND,
                    (false, true) => FOREGROUND,
                    (false, false) => DIM,
                };
                unsafe { SetTextColor(hdc, ink) };
                let inner = Rect { left: cell.left + pad, right: (cell.right - pad).max(cell.left + pad), ..cell };
                text(hdc, title, &mut win(inner), DT_CENTER);
            }
        });
    });
}

/// The tab at client `p`.
fn tab_at(window: HWND, p: Point) -> Option<HWND> {
    BARS.with_borrow(|bars| {
        let of = &bars.iter().find(|b| b.window == window)?.of;
        let client = Rect { left: 0, top: 0, right: of.at.width(), bottom: of.at.height() };
        let i = cells(client, of.tabs.len()).iter().position(|r| r.contains(p))?;
        of.tabs.get(i).copied()
    })
}

fn set_pressed(window: HWND, pressed: Option<(HWND, Point)>) -> Option<(HWND, Point)> {
    BARS.with_borrow_mut(|bars| std::mem::replace(&mut bars.iter_mut().find(|b| b.window == window)?.pressed, pressed))
}

fn pressed(window: HWND) -> Option<(HWND, Point)> {
    BARS.with_borrow(|bars| bars.iter().find(|b| b.window == window)?.pressed)
}

fn on_screen(window: HWND, p: Point) -> Point {
    let mut at = POINT { x: p.x, y: p.y };
    let _ = unsafe { ClientToScreen(window, &mut at) };
    Point { x: at.x, y: at.y }
}

unsafe extern "system" fn wndproc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let at = || Point { x: (lparam.0 & 0xFFFF) as i16 as i32, y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32 };
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(window);
            LRESULT(0)
        }
        // The tab gets focus from the shell, not the bar from Windows.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            if let Some(tab) = tab_at(window, at()) {
                set_pressed(window, Some((tab, on_screen(window, at()))));
                unsafe { SetCapture(window) };
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((tab, from)) = pressed(window) {
                let to = on_screen(window, at());
                let (x, y) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
                if (to.x - from.x).abs() > x || (to.y - from.y).abs() > y {
                    let _ = unsafe { ReleaseCapture() };
                    desktop::drag_tab(tab, to);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was = set_pressed(window, None);
            let _ = unsafe { ReleaseCapture() };
            if let Some((tab, _)) = was
                && tab_at(window, at()) == Some(tab)
            {
                desktop::activate(tab);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            set_pressed(window, None);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}
