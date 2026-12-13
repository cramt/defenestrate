//! Panels: shell.json's `panels`, bars along a monitor's edge with
//! widgets in them, as Plasma's are. bar.rs says where they and their
//! widgets go; this makes the windows, draws them and takes their clicks.
//!
//! A bar is an ordinary window of the shell's, not topmost, kept at the
//! bottom of the z-order and never activated: tiles and maximized windows
//! stop at its edge (its strip is out of their area), and anything that
//! covers the whole monitor, a fullscreen game or an F11 browser, goes over
//! it with no check of ours. An autohidden one is the exception while it's
//! out: it's then topmost, over the windows, until the pointer has left it
//! for a second (COSMIC's autohide wait_time).
//!
//! Without panels none of this runs, and nothing is reserved anywhere.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DT_CENTER, DT_LEFT, DeleteDC, DeleteObject, EndPaint,
    FillRect, GetTextExtentPoint32W, HDC, InvalidateRect, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW,
    KillTimer, LoadCursorW, MA_NOACTIVATE, RegisterClassW, SW_MINIMIZE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetTimer, SetWindowPos,
    ShowWindowAsync, WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

use crate::bar::{self, HANDLE, Length, Strip};
use crate::display::{self, Edid};
use crate::media::{self, Source, Transport};
use crate::monitors::Monitor;
use crate::popup::{BACKGROUND, DIM, FOREGROUND, SELECTED, font, text};
use crate::settings::{self, Edge, Monitors, Panel, Time, Widget};
use crate::tree::Rect;
use crate::wm::{Command, Desk, Place, WorkspaceId};
use crate::{desktop, keys, log, modes, scaled_at};

/// A bar's WM_TIMER ids.
const CLOCK_TIMER: usize = 1;
const HIDE_TIMER: usize = 2;
/// winuser.h's, which the windows crate only has with Win32_UI_Controls.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// How long an autohidden bar stays out after the pointer leaves it.
const HIDE_AFTER_MS: u32 = 1000;
/// The longest a task list's button gets, in pixels at 100% scale.
const TASK_MAX: i32 = 240;
/// Space either side of text, in pixels at 100% scale.
const PAD: i32 = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Fixed,
    /// `out`: shown in full, rather than as the handle along its edge.
    Autohide { out: bool },
}

/// What a click on part of a bar does.
#[derive(Clone, Copy, Debug)]
enum Hit {
    Workspace(usize),
    Window(HWND),
    Media(Transport),
}

/// One panel on one monitor.
struct Bar {
    window: HWND,
    /// Its index in shell.json's `panels`.
    panel: usize,
    output: crate::wm::OutputId,
    /// The whole of its monitor.
    monitor: Rect,
    /// Where it is when shown in full, on screen.
    strip: Rect,
    edge: Edge,
    mode: Mode,
    dpi: u32,
    /// As drawn last; refresh() redraws when it changes.
    desk: Option<Desk<HWND>>,
    /// The task list's windows in the order they came, with their titles.
    tasks: Vec<(HWND, String)>,
    clock: String,
    /// Where each clickable thing was drawn last, in client coordinates.
    hits: Vec<(Rect, Hit)>,
}

impl Bar {
    fn panel(&self) -> &'static Panel {
        &settings::get().panels[self.panel]
    }

    /// Where its window goes now: the strip, or an autohidden one's handle.
    fn at(&self) -> Rect {
        match self.mode {
            Mode::Autohide { out: false } => bar::along(self.strip, self.edge, scaled_at(HANDLE, self.dpi)),
            _ => self.strip,
        }
    }
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
}

/// Whether a panel is meant for monitor `m`.
fn shows_on(which: &Monitors, m: &Monitor) -> bool {
    match which {
        Monitors::All => true,
        Monitors::Primary => m.primary,
        Monitors::Display { model, serial } => modes::edid(&m.id.0).is_some_and(|e| display::names(model, serial.as_ref(), &Edid::parse(&e))),
    }
}

/// Puts every panel on the monitors it's for, making, moving and removing
/// their windows to match, and returns each monitor with the area left for
/// windows. With no panels that's the whole of every monitor, and no
/// window is made.
pub fn arrange(monitors: &[Monitor]) -> Vec<Place> {
    let panels = &settings::get().panels;
    let mut want: Vec<(usize, &Monitor, Rect, Mode)> = Vec::new();
    let places = monitors
        .iter()
        .map(|m| {
            let mine: Vec<(usize, &Panel)> = panels.iter().enumerate().filter(|(_, p)| shows_on(&p.monitors, m)).collect();
            let strips: Vec<Strip> = mine
                .iter()
                .map(|(_, p)| {
                    let thickness = scaled_at(p.size.px().into(), m.dpi);
                    Strip { edge: p.edge, thickness, reserved: if p.autohide { scaled_at(HANDLE, m.dpi) } else { thickness } }
                })
                .collect();
            let (at, area) = bar::lay_out(m.rect, &strips);
            for (&(i, p), r) in mine.iter().zip(at) {
                want.push((i, m, r, if p.autohide { Mode::Autohide { out: false } } else { Mode::Fixed }));
            }
            Place { id: m.id.clone(), bounds: m.rect, area }
        })
        .collect();
    if !panels.is_empty() || BARS.with_borrow(|b| !b.is_empty()) {
        place_bars(want);
    }
    places
}

fn place_bars(want: Vec<(usize, &Monitor, Rect, Mode)>) {
    let mut old = BARS.take();
    let mut bars = Vec::new();
    for (panel, m, strip, mode) in want {
        let p = &settings::get().panels[panel];
        let reused = old.iter().position(|b| b.panel == panel && b.output == m.id).map(|i| old.remove(i));
        let bar = match reused {
            Some(b) => Bar { strip, monitor: m.rect, dpi: m.dpi, mode, hits: Vec::new(), ..b },
            None => match create() {
                Ok(window) => Bar {
                    window,
                    panel,
                    output: m.id.clone(),
                    monitor: m.rect,
                    strip,
                    edge: p.edge,
                    mode,
                    dpi: m.dpi,
                    desk: None,
                    tasks: Vec::new(),
                    clock: String::new(),
                    hits: Vec::new(),
                },
                Err(e) => {
                    log(&format!("panel {panel}: creating its window on {} failed: {e}", m.id.0));
                    continue;
                }
            },
        };
        log(&format!("panel {panel} on {}: {:?} edge, {:?}, {:?}", m.id.0, p.edge, strip, mode));
        bars.push(bar);
    }
    for b in old {
        unsafe {
            let _ = DestroyWindow(b.window);
        }
    }
    let shown: Vec<(HWND, Rect, bool)> = bars.iter().map(|b| (b.window, b.at(), has_clock(b.panel()))).collect();
    BARS.set(bars);
    for (window, at, clock) in shown {
        put(window, at, false);
        if clock {
            unsafe { SetTimer(Some(window), CLOCK_TIMER, 1000, None) };
        }
    }
    refresh();
}

fn has_clock(p: &Panel) -> bool {
    p.widgets.iter().any(|w| matches!(w, Widget::Clock { .. }))
}

/// Whether a bar that's always on screen shows the time on the monitor
/// `p` is on, so the launcher needn't (launcher.rs).
pub fn clock_shown_at(p: crate::tree::Point) -> bool {
    BARS.with_borrow(|bars| bars.iter().any(|b| b.mode == Mode::Fixed && b.monitor.contains(p) && has_clock(b.panel())))
}

/// Whether any panel lists windows, which then need their titles watched.
pub fn shows_titles() -> bool {
    settings::get().panels.iter().any(|p| p.widgets.contains(&Widget::TaskList))
}

fn create() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("DefenestratePanel");
        // Registering it again fails harmlessly.
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, class, w!("defenestrate panel"), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance), None)
    }
}

/// Shows `window` at `at`: over everything while an autohidden bar is out,
/// else at the bottom of the z-order, under every window.
fn put(window: HWND, at: Rect, over: bool) {
    unsafe {
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        if over {
            let _ = SetWindowPos(window, Some(HWND_TOPMOST), at.left, at.top, at.width(), at.height(), flags);
        } else {
            // Out of the topmost band first: HWND_BOTTOM alone keeps a
            // topmost window topmost.
            let _ = SetWindowPos(window, Some(HWND_NOTOPMOST), at.left, at.top, at.width(), at.height(), flags);
            let _ = SetWindowPos(window, Some(HWND_BOTTOM), at.left, at.top, at.width(), at.height(), flags);
        }
    }
}

fn local_time() -> Time {
    let t = unsafe { GetLocalTime() };
    Time { year: t.wYear, month: t.wMonth, day: t.wDay, weekday: t.wDayOfWeek, hour: t.wHour, minute: t.wMinute, second: t.wSecond }
}

/// What the bar's clocks show now, to tell when they need redrawing.
fn clock_text(p: &Panel) -> String {
    let now = local_time();
    p.widgets
        .iter()
        .filter_map(|w| if let Widget::Clock { format } = w { Some(format.format(now)) } else { None })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Redraws the bars whose workspaces, windows or titles changed: after
/// every change to the window manager's state, and when a title does.
pub fn refresh() {
    let changed: Vec<HWND> = BARS.with_borrow_mut(|bars| {
        bars.iter_mut()
            .filter_map(|b| {
                let desk = desktop::desk(&b.output);
                let lists = b.panel().widgets.contains(&Widget::TaskList);
                let mut tasks = b.tasks.clone();
                if lists {
                    let now = desk.as_ref().map(|d| d.windows.clone()).unwrap_or_default();
                    let mut order: Vec<HWND> = tasks.iter().map(|&(w, _)| w).collect();
                    bar::keep_order(&mut order, &now);
                    tasks = order.into_iter().map(|w| (w, desktop::window_text(w))).collect();
                }
                if desk == b.desk && tasks == b.tasks {
                    return None;
                }
                b.desk = desk;
                b.tasks = tasks;
                Some(b.window)
            })
            .collect()
    });
    for w in changed {
        redraw(w);
    }
}

fn redraw(w: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(w), None, false);
    }
}

/// Text's width and height in `hdc`'s font.
fn extent(hdc: HDC, s: &str) -> (i32, i32) {
    let wide: Vec<u16> = s.encode_utf16().collect();
    let mut size = SIZE::default();
    let _ = unsafe { GetTextExtentPoint32W(hdc, &wide, &mut size) };
    (size.cx, size.cy)
}

fn fill(hdc: HDC, r: Rect, colour: windows::Win32::Foundation::COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(colour);
        FillRect(hdc, &win(r), brush);
        let _ = DeleteObject(brush.into());
    }
}

fn win(r: Rect) -> RECT {
    RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// Media glyphs from the Nerd Font the shell draws with (Font Awesome's
/// step-backward, play and pause, step-forward).
const MEDIA: [(Transport, &str); 3] =
    [(Transport::Previous, "\u{f048}"), (Transport::PlayPause, "\u{f04b}\u{f04c}"), (Transport::Next, "\u{f051}")];

/// Draws bar `b` into `hdc` over `client`, returning where its clickable
/// parts went.
fn draw(b: &Bar, hdc: HDC, client: Rect) -> Vec<(Rect, Hit)> {
    fill(hdc, client, BACKGROUND);
    if matches!(b.mode, Mode::Autohide { out: false }) {
        return Vec::new();
    }
    let p = b.panel();
    let horizontal = p.edge.horizontal();
    let thickness = if horizontal { client.height() } else { client.width() };
    let pad = scaled_at(PAD, b.dpi);
    let now = local_time();
    let empty = Desk { active: 0, occupied: Default::default(), windows: Vec::new(), minimized: Vec::new(), focused: None };
    let desk = b.desk.as_ref().unwrap_or(&empty);
    let workspaces: Vec<usize> = (0..desk.occupied.len()).filter(|&i| desk.occupied[i] || i == desk.active).collect();
    let lengths: Vec<Length> = p
        .widgets
        .iter()
        .map(|w| match w {
            Widget::Workspaces => Length::Fixed(thickness * workspaces.len() as i32),
            Widget::Clock { format } if horizontal => Length::Fixed(extent(hdc, &format.format(now)).0 + 2 * pad),
            Widget::Clock { .. } => Length::Fixed(extent(hdc, "0").1 + 2 * pad),
            Widget::MediaControls => Length::Fixed(thickness * MEDIA.len() as i32),
            Widget::TaskList | Widget::Spacer => Length::Fill,
        })
        .collect();
    let mut hits = Vec::new();
    for (w, r) in p.widgets.iter().zip(bar::widgets(client, horizontal, &lengths)) {
        match w {
            Widget::Workspaces => {
                for (&i, cell) in workspaces.iter().zip(bar::split(r, horizontal, workspaces.len(), thickness)) {
                    if i == desk.active {
                        fill(hdc, cell, SELECTED);
                    }
                    unsafe { SetTextColor(hdc, if desk.occupied[i] { FOREGROUND } else { DIM }) };
                    text(hdc, &(i + 1).to_string(), &mut win(cell), DT_CENTER);
                    hits.push((cell, Hit::Workspace(i)));
                }
            }
            Widget::TaskList => {
                let max = if horizontal { scaled_at(TASK_MAX, b.dpi) } else { thickness };
                for (&(window, ref title), cell) in b.tasks.iter().zip(bar::split(r, horizontal, b.tasks.len(), max)) {
                    if desk.focused == Some(window) {
                        fill(hdc, cell, SELECTED);
                    }
                    unsafe { SetTextColor(hdc, if desk.minimized.contains(&window) { DIM } else { FOREGROUND }) };
                    let inner = Rect { left: cell.left + pad, right: (cell.right - pad).max(cell.left + pad), ..cell };
                    text(hdc, title, &mut win(inner), DT_LEFT);
                    hits.push((cell, Hit::Window(window)));
                }
            }
            Widget::Clock { format } => {
                unsafe { SetTextColor(hdc, FOREGROUND) };
                text(hdc, &format.format(now), &mut win(r), DT_CENTER);
            }
            Widget::MediaControls => {
                unsafe { SetTextColor(hdc, FOREGROUND) };
                for (&(t, glyph), cell) in MEDIA.iter().zip(bar::split(r, horizontal, MEDIA.len(), thickness)) {
                    text(hdc, glyph, &mut win(cell), DT_CENTER);
                    hits.push((cell, Hit::Media(t)));
                }
            }
            Widget::Spacer => {}
        }
    }
    hits
}

fn paint(window: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let screen = BeginPaint(window, &mut ps);
        let mut c = RECT::default();
        let _ = GetClientRect(window, &mut c);
        let client = Rect { left: 0, top: 0, right: c.right, bottom: c.bottom };
        // Drawn off screen and copied in one go, so the clock ticking
        // doesn't flicker the bar.
        let hdc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, client.width().max(1), client.height().max(1));
        let old = SelectObject(hdc, bitmap.into());
        SetBkMode(hdc, TRANSPARENT);
        BARS.with_borrow_mut(|bars| {
            if let Some(b) = bars.iter_mut().find(|b| b.window == window) {
                SelectObject(hdc, font(b.dpi).into());
                b.hits = draw(b, hdc, client);
            }
        });
        let _ = BitBlt(screen, 0, 0, client.width(), client.height(), Some(hdc), 0, 0, SRCCOPY);
        SelectObject(hdc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(hdc);
        let _ = EndPaint(window, &ps);
    }
}

fn click(window: HWND, x: i32, y: i32) {
    let found = BARS.with_borrow(|bars| {
        let b = bars.iter().find(|b| b.window == window)?;
        let hit = b.hits.iter().find(|(r, _)| r.contains(crate::tree::Point { x, y })).map(|&(_, h)| h)?;
        Some((hit, b.desk.as_ref().and_then(|d| d.focused), b.desk.as_ref().map(|d| d.minimized.clone()).unwrap_or_default()))
    });
    let Some((hit, focused, minimized)) = found else { return };
    match hit {
        // The pointer is on this bar's monitor, so that's the one that switches.
        Hit::Workspace(i) => {
            if let Some(id) = WorkspaceId::from_key(i as u32 + 1) {
                desktop::command(Command::Switch(id), keys::hold());
            }
        }
        // COSMIC's app list: the focused one minimizes, any other comes up.
        Hit::Window(w) if focused == Some(w) && !minimized.contains(&w) => unsafe {
            let _ = ShowWindowAsync(w, SW_MINIMIZE);
        },
        Hit::Window(w) => desktop::activate(w),
        Hit::Media(t) => media::send(t, Source::Panel),
    }
}

/// An autohidden bar comes out (`out`) or goes back to its handle.
fn slide(window: HWND, out: bool) {
    let at = BARS.with_borrow_mut(|bars| {
        let b = bars.iter_mut().find(|b| b.window == window)?;
        let Mode::Autohide { out: was } = b.mode else { return None };
        if was == out {
            return None;
        }
        b.mode = Mode::Autohide { out };
        Some(b.at())
    });
    if let Some(at) = at {
        put(window, at, out);
        redraw(window);
    }
}

fn is_autohide(window: HWND) -> bool {
    BARS.with_borrow(|bars| bars.iter().any(|b| b.window == window && matches!(b.mode, Mode::Autohide { .. })))
}

fn pointer_inside(window: HWND) -> bool {
    let mut p = POINT::default();
    let mut r = RECT::default();
    unsafe {
        GetCursorPos(&mut p).is_ok()
            && windows::Win32::UI::WindowsAndMessaging::GetWindowRect(window, &mut r).is_ok()
            && (r.left..r.right).contains(&p.x)
            && (r.top..r.bottom).contains(&p.y)
    }
}

unsafe extern "system" fn wndproc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(window);
            LRESULT(0)
        }
        // Clicks leave focus where it was, as a taskbar's do.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP => {
            let (x, y) = ((lparam.0 & 0xFFFF) as i16 as i32, ((lparam.0 >> 16) & 0xFFFF) as i16 as i32);
            click(window, x, y);
            LRESULT(0)
        }
        WM_MOUSEMOVE if is_autohide(window) => {
            unsafe {
                let _ = KillTimer(Some(window), HIDE_TIMER);
                let mut track = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: window, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut track);
            }
            slide(window, true);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            unsafe { SetTimer(Some(window), HIDE_TIMER, HIDE_AFTER_MS, None) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == HIDE_TIMER => {
            unsafe {
                let _ = KillTimer(Some(window), HIDE_TIMER);
            }
            // Back on it in the meantime: its next move starts this again.
            if !pointer_inside(window) {
                slide(window, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == CLOCK_TIMER => {
            let changed = BARS.with_borrow_mut(|bars| {
                let b = bars.iter_mut().find(|b| b.window == window)?;
                let now = clock_text(b.panel());
                (now != b.clock).then(|| b.clock = now)
            });
            if changed.is_some() {
                redraw(window);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}
