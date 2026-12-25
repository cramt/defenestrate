//! The window manager's hands and eyes: WinEvent hooks feed `Wm` the
//! windows that come and go, and `apply` makes the screen match the
//! `Effects` it returns. Super+drags (keys.rs) and the window switcher's
//! choice (switcher.rs) are carried out here too. Runs entirely on the
//! shell's one GUI thread.
//!
//! Monitors come from monitors.rs; WM_DISPLAYCHANGE reads them again.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TokenElevation, TokenIntegrityLevel, TokenUIAccess,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, INPUT, INPUT_MOUSE, SendInput, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, EnumWindows, GA_ROOT,
    GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetClipCursor, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindow, IsHungAppWindow, RemovePropW, SetPropW, ShowWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM, HWND_TOP, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, KillTimer, PostMessageW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOWNA, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetCursorPos, SetForegroundWindow,
    SetTimer, SetWindowPos, ShowWindowAsync, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::classify::{Facts, Fit, Process, Verdict, Why, app_id, classify};
use crate::keys::{Button, Drag};
use crate::motion::{Animator, Pace, Scene};
use crate::follow::{Follow, Timer, confined};
use crate::geometry::{Direction, Gaps, Point, Rect, Size, carried, clipped, corner_resized, letterboxed, shifted};
use crate::throttle::{Ask, Moves};
use crate::monitors::{self, Monitor};
use crate::{captions, hint, keys, panel, preview, tabs};
use crate::overlay::{self, Look};
use crate::settings;
use crate::wm::{Carried, Command, Desk, Effects, Grab, Hold, OutputId, Part, Place, Screens, Tiling, Warp, Wm};
use crate::{log, scaled_at};

/// Posted to the shell's window for every WinEvent: wparam the event,
/// lparam the window. Hook callbacks only post, so all state changes
/// happen in one place, from the message loop.
pub const WM_WINEVENT: u32 = WM_APP + 1;
pub use crate::overlay::WM_FRAME;

/// The shell's window's WM_TIMER ids.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TimerId {
    /// The windows whose title bars came or went, or that crossed to a
    /// monitor with another DPI, should be placed again (`sync_captions`).
    Replace = 0xdf1,
    /// focus_follows_cursor's delay ran out.
    Follow = 0xdf2,
    /// Sends moves held back by `set_pos`.
    Flush = 0xdf3,
    /// Whether the windows placed last took the size they were given
    /// (`check_fits`).
    Fit = 0xdf4,
    /// Hides the tabs that went behind another (`hide_back_tab`).
    Tabs = 0xdf5,
}

impl TimerId {
    fn from_id(id: usize) -> Option<TimerId> {
        [TimerId::Replace, TimerId::Follow, TimerId::Flush, TimerId::Fit, TimerId::Tabs].into_iter().find(|&t| t as usize == id)
    }

    /// Starts it, or restarts it if it's running.
    fn set(self, ms: u32) {
        unsafe { SetTimer(Some(EVENTS_TO.get()), self as usize, ms, None) };
    }

    fn kill(self) {
        unsafe {
            let _ = KillTimer(Some(EVENTS_TO.get()), self as usize);
        }
    }
}

/// How long, once nothing moves, the overlay waits for the windows that
/// slid or faded out to be hidden, so they don't flash as it goes. A hung
/// app's window doesn't get longer than this.
const SETTLE: Duration = Duration::from_millis(100);

/// How long after the last placement a window's size is read back, for
/// whether it took its tile (classify::Fit): COSMIC's TilingBlocker waits
/// as long for apps to resize. Each placement restarts it, so a layout
/// that's still changing (title bars going, Replace) is checked once done.
const FIT_CHECK_MS: u32 = 500;
/// How many times a window that hasn't handled its move yet is given
/// another FIT_CHECK_MS, before its size is read as it is.
const FIT_CHECK_TRIES: u8 = 4;

/// How long a tab stays on screen once another came to the front: that one
/// is over it as soon as its app has shown it, and until then the desktop
/// would show in between.
const TAB_LINGER_MS: u32 = 50;

/// Marks a window the shell hid, on the window itself, so a shell that
/// crashed shows it when it starts again.
const HIDDEN: PCWSTR = w!("defenestrate.hidden");

#[derive(Clone, Copy)]
enum Dragging {
    /// A tile, or a stack, from the tiling or a tab bar. The window itself
    /// stays where it is until it's dropped, as do the tiles it moves out of
    /// the way: the overlay draws it all (`draw`).
    Tile { w: HWND, from: Point, start: RECT },
    /// A floating window following the pointer.
    Float { w: HWND, from: Point, start: RECT },
    /// The edge between two tiles.
    Split,
    /// A floating window's corner.
    FloatCorner { w: HWND, from: Point, start: RECT, corner: [Direction; 2] },
}

/// Which windows Windows lets the shell move. UIPI keeps a process from
/// moving, sending input to or hooking the input of windows above its
/// integrity level, i.e. elevated ones.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Reach {
    /// Elevated, or with uiAccess, which bypasses UIPI without elevation:
    /// https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-10/security/threat-protection/security-policy-settings/user-account-control-only-elevate-uiaccess-applications-that-are-installed-in-secure-locations
    Every,
    /// Medium integrity without uiAccess, e.g. the signature check failed.
    SameLevel,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// The shell is picking up the windows already open: those shouldn't
    /// fade in.
    Starting,
    Idle,
    /// The overlay is up, drawing motion.rs's frames.
    Running,
    /// Done moving; waiting until `until` at most for what left to be hidden.
    Settling { until: Duration },
}

impl Phase {
    /// The overlay is up.
    fn animating(self) -> bool {
        matches!(self, Phase::Running | Phase::Settling { .. })
    }
}

thread_local! {
    static WM: RefCell<Option<Wm<HWND>>> = const { RefCell::new(None) };
    static ANIM: RefCell<Option<Animator<Part<HWND>>>> = const { RefCell::new(None) };
    static PHASE: Cell<Phase> = const { Cell::new(Phase::Starting) };
    static EPOCH: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Windows to hide once the animation is over: until then they're
    /// what slides or fades out.
    static DEFERRED: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    /// Windows asked to move that haven't yet: where they were, and where
    /// they're going.
    static PENDING: RefCell<Vec<(HWND, RECT, RECT)>> = const { RefCell::new(Vec::new()) };
    /// Moves sent that the window hasn't handled yet (`set_pos`).
    static MOVES: RefCell<Moves<HWND, RECT>> = const { RefCell::new(Moves::new()) };
    static EVENTS_TO: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static REACH: Cell<Reach> = const { Cell::new(Reach::SameLevel) };
    static DRAGGING: Cell<Option<Dragging>> = const { Cell::new(None) };
    /// Watches window titles, while something shows them.
    static TITLES: Cell<Option<HWINEVENTHOOK>> = const { Cell::new(None) };
    /// Windows the shell took the title bar from.
    static STRIPPED: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    /// Set while a monitor change is laid out: Windows minimized what was
    /// on a monitor that went away, which `place` restores.
    static SCREEN_CHANGING: Cell<bool> = const { Cell::new(false) };
    /// A window is being moved or sized by its own title bar or borders.
    static MOVING: Cell<bool> = const { Cell::new(false) };
    static FOLLOW: RefCell<Follow<HWND>> = RefCell::new(Follow::new());
    static MONITORS: RefCell<Vec<Monitor>> = const { RefCell::new(Vec::new()) };
    /// Windows whose verdict is in the log already, with the title it had.
    static LOGGED: RefCell<HashMap<usize, String>> = RefCell::new(HashMap::new());
    /// Unowned dialogs on screen (Why::Dialog), kept above the tiles.
    static DIALOGS: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
    /// Windows placed whose size is to be read back, and how many times
    /// each has been put off.
    static CHECKS: RefCell<Vec<(HWND, u8)>> = const { RefCell::new(Vec::new()) };
}

/// Each monitor with the area its panels leave for windows.
fn screens(list: &[Place]) -> Screens {
    Screens::places(list.to_vec()).expect("monitors() never returns none")
}

/// What a panel on `output` shows (panel.rs).
pub fn desk(output: &OutputId) -> Option<Desk<HWND>> {
    WM.with_borrow(|wm| wm.as_ref()?.desk(output))
}

/// The DPI of the monitor `p` is on (the primary's if none).
fn dpi_at(p: Point) -> u32 {
    MONITORS.with_borrow(|ms| ms.iter().find(|m| m.rect.contains(p)).or(ms.first()).map_or(96, |m| m.dpi))
}

fn monitor_of(r: Rect) -> Option<OutputId> {
    let c = r.centre();
    MONITORS.with_borrow(|ms| ms.iter().find(|m| m.rect.contains(c)).map(|m| m.id.clone()))
}

/// The whole of the monitor `r`'s centre is on.
fn monitor_around(r: Rect) -> Rect {
    let c = r.centre();
    MONITORS.with_borrow(|ms| ms.iter().find(|m| m.rect.contains(c)).map(|m| m.rect)).unwrap_or_else(desktop_bounds)
}

/// The box around every monitor, which the animation overlay covers.
fn desktop_bounds() -> Rect {
    MONITORS.with_borrow(|ms| {
        ms.iter().map(|m| m.rect).reduce(|a, b| Rect { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) })
    })
    .unwrap_or_else(|| unsafe { Rect { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) } })
}

fn cursor() -> Option<Point> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok().map(|()| Point { x: p.x, y: p.y })
}

/// One hold of the modifiers, from keys.rs, for the command being run.
pub fn command(c: Command, hold: Hold) {
    update(|wm| Some(wm.command(c, hold)));
}

/// Where the launcher and the switcher open: the monitor the pointer is
/// on, as COSMIC opens them on the active output. With its DPI.
pub fn overlay_spot() -> (Rect, u32) {
    let at = WM.with_borrow_mut(|wm| {
        let wm = wm.as_mut()?;
        if let Some(p) = cursor() {
            wm.pointer(p);
        }
        Some(wm.active_area())
    });
    let area = at.unwrap_or_else(desktop_bounds);
    (area, dpi_at(area.centre()))
}

/// Runs `f` on the state and applies what it returns, with the state no
/// longer borrowed: moving, showing and focusing windows pumps messages,
/// and those can land back here.
fn update(f: impl FnOnce(&mut Wm<HWND>) -> Option<Effects<HWND>>) {
    let pointer = cursor();
    let fx = WM.with_borrow_mut(|wm| {
        let wm = wm.as_mut()?;
        // COSMIC's active output follows every pointer motion; asking where
        // the pointer is now comes to the same thing.
        if let Some(p) = pointer {
            wm.pointer(p);
        }
        let fx = f(wm)?;
        let fx = if SCREEN_CHANGING.get() { fx } else { minimized_by_app(wm, fx) };
        // Our own focusing may not come back as a foreground event, and the
        // switcher's order mustn't depend on it.
        if let Some(w) = fx.focus {
            wm.focused(w);
        }
        Some(fx)
    });
    if let Some(fx) = fx {
        apply(fx);
        sync_captions();
    }
    sync_tabs();
    sync_marker();
    sync_hint();
    panel::refresh();
}

/// The active hint goes around the focused window, if it's managed, shown,
/// not maximized (as in COSMIC) and really has the keyboard. It's hidden
/// while anything moves: animations (the overlay draws then), drags, or a
/// game covering the screen.
fn sync_hint() {
    if settings::get().active_hint.is_none() {
        return;
    }
    let at = || {
        if PHASE.get().animating() || DRAGGING.get().is_some() || MOVING.get() {
            return None;
        }
        let (w, tile) = WM.with_borrow(|wm| wm.as_ref().and_then(Wm::hinted))?;
        if unsafe { GetForegroundWindow() } != w || fullscreen_app() {
            return None;
        }
        tile.or_else(|| visible_frame(w).map(|(_, r)| r))
    };
    hint::show(at());
}

/// The tab bars of the stacks on screen. The overlay draws ones on their
/// way out too, so those go once it's done.
fn sync_tabs() {
    let bars = WM.with_borrow(|wm| wm.as_ref().map(Wm::bars)).unwrap_or_default();
    tabs::sync(bars, PHASE.get().animating());
    watch_titles();
}

/// Where the dragged tile would drop, or what swap mode would swap with.
fn sync_marker() {
    preview::show(WM.with_borrow(|wm| wm.as_ref().and_then(Wm::marker)));
}

/// Titles only matter to a task list and to tab bars; without either the
/// shell isn't woken for every title any app changes.
fn watch_titles() {
    let want = panel::shows_titles() || tabs::any();
    match (want, TITLES.get()) {
        (true, None) => {
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            let hook = unsafe { SetWinEventHook(EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, None, Some(on_winevent), 0, 0, flags) };
            if hook.is_invalid() {
                log("SetWinEventHook(EVENT_OBJECT_NAMECHANGE) failed");
            } else {
                TITLES.set(Some(hook));
            }
        }
        (false, Some(hook)) => {
            let _ = unsafe { UnhookWinEvent(hook) };
            TITLES.set(None);
        }
        _ => {}
    }
}

/// Shows a window again that the shell hid.
fn show_window(w: HWND) {
    unsafe {
        let _ = RemovePropW(w, HIDDEN);
        let _ = ShowWindowAsync(w, SW_SHOWNA);
    }
}

fn hide_window(w: HWND) {
    unsafe {
        let _ = SetPropW(w, HIDDEN, Some(HANDLE(std::ptr::without_provenance_mut(1))));
        let _ = ShowWindowAsync(w, SW_HIDE);
    }
}

/// Shows a window a shell before this one hid and didn't get to show again.
/// Waits for it, unlike `show_window`: what's visible is picked up next.
fn unhide(w: HWND) {
    unsafe {
        if RemovePropW(w, HIDDEN).is_ok() && !IsHungAppWindow(w).as_bool() {
            let _ = ShowWindow(w, SW_SHOWNA);
            log(&format!("window {:#x}: left hidden by the shell before; shown again", w.0 as usize));
        }
    }
}

pub fn start(events_to: HWND) {
    EVENTS_TO.set(events_to);
    let me = unsafe { GetCurrentProcess() };
    let (elevated, ui_access) = (is_elevated(me), token_flag(me, TokenUIAccess));
    let reach = if elevated || ui_access { Reach::Every } else { Reach::SameLevel };
    log(&format!("TokenElevation={} TokenUIAccess={} ({}): managing {reach:?} windows", elevated as u8, ui_access as u8, token_summary(me)));
    if crate::handoff::BUILD == crate::handoff::Build::UiAccess && !ui_access {
        log("Windows started the uiAccess build without uiAccess: is its certificate (CN=defenestrate shell) in the machine's Trusted Root store?");
    }
    REACH.set(reach);
    let found = monitors::monitors();
    log(&format!("monitors: {}", monitors::describe(&found)));
    // Its WM_DISPLAYCHANGE lays out the tiles again at the new size.
    monitors::set_modes(&found);
    let places = panel::arrange(&found);
    monitors::set_work_areas(&found, &places);
    // One hint for every monitor, at the primary's size, which is first.
    let dpi = found.first().map_or(96, |m| m.dpi);
    let config = settings::get();
    let gaps = Gaps { outer: config.gaps.outer.into(), inner: config.gaps.inner.into() };
    let tiling = Tiling {
        gaps,
        autotile: config.autotile,
        behavior: config.autotile_behavior,
        cursor_follows_focus: config.cursor_follows_focus,
        activation_policy: config.activation_policy,
    };
    WM.set(Some(Wm::with_tiling(screens(&places), tiling)));
    if let Some(h) = config.active_hint
        && let Err(e) = hint::create(h, scaled_at(i32::from(h.thickness.get()), dpi))
    {
        log(&format!("creating the active hint failed: {e}"));
    }
    MONITORS.set(found);
    EPOCH.set(Some(Instant::now()));
    if let Err(e) = preview::create() {
        log(&format!("creating the drop preview failed: {e}"));
    }
    match overlay::create(events_to) {
        Ok(()) => log(&format!("window animations {}", if overlay::enabled() { "on" } else { "off (Animation effects)" })),
        Err(e) => log(&format!("creating the animation overlay failed: {e}")),
    }

    let mut existing: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM((&raw mut existing) as isize));
    }
    for &w in &existing {
        captions::restore(w);
        unhide(w);
    }
    // EnumWindows goes top of the z-order down; adding bottom-up leaves
    // the topmost window focused, as it was.
    for w in existing.into_iter().rev() {
        if !visible(w) {
            continue;
        }
        let judged = judge(w);
        log_verdict(w, &judged, take(w, &judged));
        if judged.verdict == Verdict::Tile {
            if unsafe { IsIconic(w) }.as_bool() {
                WM.with_borrow_mut(|wm| wm.as_mut().map(|wm| wm.add_minimized(w)));
            } else {
                // A restarted shell keeps each window on its monitor.
                let centre = visible_frame(w).map(|(_, r)| r.centre());
                update(|wm| {
                    Some(match centre {
                        Some(c) => wm.add_at(w, c),
                        None => wm.add(w),
                    })
                });
            }
        }
    }
    PHASE.set(Phase::Idle);

    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    // Narrow ranges: one spanning everything would wake the shell for
    // every cursor move (EVENT_OBJECT_LOCATIONCHANGE).
    for (min, max) in [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ] {
        let hook = unsafe { SetWinEventHook(min, max, None, Some(on_winevent), 0, 0, flags) };
        if hook.is_invalid() {
            log(&format!("SetWinEventHook({min:#x}..{max:#x}) failed"));
        }
    }
    watch_titles();
}

unsafe extern "system" fn collect(w: HWND, out: LPARAM) -> BOOL {
    unsafe { (*(out.0 as *mut Vec<HWND>)).push(w) };
    true.into()
}

unsafe extern "system" fn on_winevent(_: HWINEVENTHOOK, event: u32, w: HWND, object: i32, child: i32, _: u32, _: u32) {
    // OBJID_WINDOW and CHILDID_SELF: the window itself, not a caret,
    // cursor or control inside it.
    if object != 0 || child != 0 || w.is_invalid() {
        return;
    }
    unsafe {
        let _ = PostMessageW(Some(EVENTS_TO.get()), WM_WINEVENT, WPARAM(event as usize), LPARAM(w.0 as isize));
    }
}

pub fn on_event(event: u32, w: HWND) {
    if event == EVENT_OBJECT_NAMECHANGE {
        tabs::retitled(w);
        return panel::refresh();
    }
    match event {
        EVENT_SYSTEM_MOVESIZESTART => MOVING.set(true),
        EVENT_SYSTEM_MOVESIZEEND => MOVING.set(false),
        _ => {}
    }
    update(|wm| match event {
        EVENT_OBJECT_DESTROY => {
            // Handles get reused; the next window with this one is new.
            LOGGED.with_borrow_mut(|seen| seen.remove(&(w.0 as usize)));
            DIALOGS.with_borrow_mut(|d| d.retain(|&x| x != w));
            Some(wm.remove(w))
        }
        EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED | EVENT_SYSTEM_MINIMIZEEND => {
            if wm.is_minimized(w) {
                on_screen(w).then(|| wm.restored(w))
            } else if wm.is_back_tab(w) {
                // Shown by us a moment ago and since put behind again, or by
                // its app; if that wants it seen it takes the foreground too.
                on_screen(w).then(|| Effects { hide: vec![w], pace: Pace::Instant, ..Effects::default() })
            } else if wm.manages(w) {
                // Ours to show is shown already; this one showed itself.
                if on_screen(w) { wm.raised(w) } else { None }
            } else if on_screen(w) {
                let judged = judge(w);
                log_verdict(w, &judged, take(w, &judged));
                if judged.verdict == Verdict::Float(Why::Dialog) {
                    DIALOGS.with_borrow_mut(|d| {
                        if !d.contains(&w) {
                            d.push(w);
                        }
                    });
                }
                (judged.verdict == Verdict::Tile).then(|| wm.add_new(w))
            } else {
                None
            }
        }
        // Managed windows on other workspaces are hidden by us; only a
        // window on screen going invisible has really gone, or a minimized
        // one (to a tray icon, say). Checked now rather than trusted from
        // the event: by the time it arrives, a quick switch back may have
        // shown the window again, or the app restored it.
        EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED | EVENT_SYSTEM_MINIMIZESTART => {
            if (wm.is_shown(w) || wm.is_minimized(w)) && !visible(w) {
                Some(wm.remove(w))
            } else {
                (wm.is_shown(w) && unsafe { IsIconic(w) }.as_bool()).then(|| wm.minimize(w))
            }
        }
        // News of the tab that had the foreground before the one in front.
        EVENT_SYSTEM_FOREGROUND if wm.is_back_tab(w) && unsafe { GetForegroundWindow() } != w => None,
        EVENT_SYSTEM_FOREGROUND => wm.raised(w).or_else(|| {
            wm.focused(w);
            None
        }),
        _ => None,
    });
    // A game going fullscreen mid-animation gets the screen to itself at once.
    if event == EVENT_SYSTEM_FOREGROUND && PHASE.get().animating() && fullscreen_app() {
        cut();
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        // A window that took focus without ever showing as a new one gets
        // its verdict line now: borderless League's game never had one, so
        // there was nothing to say why it stayed where it was (2026-11-20).
        let root = unsafe { GetAncestor(w, GA_ROOT) };
        if !root.is_invalid() && WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| !wm.manages(root))) && on_screen(root) {
            log_verdict(root, &judge(root), None);
        }
        raise_over_tiles(w, "focused window");
        keep_dialogs_up();
        restyle_letterboxed();
    }
}

/// COSMIC draws floating windows above tiled ones, so a dialog is never
/// hidden behind a tile; on Windows, focusing a tile put it over any
/// unowned dialog. One that came up at logon without the foreground (as
/// Firefox's did at autostart, saturn 2026-11-26) could sit behind a tile
/// unseen, and an app waiting on it stays waiting. Not activated: only
/// lifted over the tiles.
fn keep_dialogs_up() {
    let dialogs = DIALOGS.with_borrow_mut(|d| {
        d.retain(|&w| visible(w));
        d.clone()
    });
    for w in dialogs {
        if on_screen(w) {
            raise_over_tiles(w, "dialog");
        }
    }
}

/// A window the shell doesn't place goes over any tile drawn over it
/// (wm::tiles_over). Logged, since why Windows left a focused one under
/// one is still unknown.
fn raise_over_tiles(w: HWND, what: &str) {
    let w = unsafe { GetAncestor(w, GA_ROOT) };
    if w.is_invalid() || WM.with_borrow(|wm| wm.as_ref().is_none_or(|wm| wm.manages(w))) {
        return;
    }
    let Some((_, at)) = visible_frame(w) else { return };
    let tiles: Vec<(HWND, Rect)> = WM
        .with_borrow(|wm| wm.as_ref().map(Wm::tiled).unwrap_or_default())
        .into_iter()
        .filter(|&t| on_screen(t))
        .filter_map(|t| Some((t, visible_frame(t)?.1)))
        .collect();
    let over = crate::wm::tiles_over(&z_order(), w, at, &tiles);
    if over.is_empty() {
        return;
    }
    let over: Vec<String> = over.iter().map(|t| format!("{:#x}", t.0 as usize)).collect();
    log(&format!("{what} {:#x} was under tile(s) {}; raising it", w.0 as usize, over.join(", ")));
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    unsafe {
        let _ = SetWindowPos(w, Some(HWND_TOP), 0, 0, 0, 0, flags);
    }
}

/// What the window switcher lists, most recently focused first: COSMIC
/// lists every toplevel, so besides the managed windows (minimized, or on
/// other workspaces) that's every window Windows' own Alt+Tab would show,
/// such as a full-screen game, or an elevated app when the shell runs
/// without uiAccess, which the shell doesn't tile. Ones never focused go
/// last, topmost first.
pub fn switchable() -> Vec<HWND> {
    let z = z_order();
    WM.with_borrow(|wm| {
        let Some(wm) = wm else { return Vec::new() };
        let ok = |w: HWND| wm.manages(w) || app_window(w);
        let mut list: Vec<HWND> = wm.recent().iter().copied().filter(|&w| ok(w)).collect();
        for w in z {
            if ok(w) && !list.contains(&w) {
                list.push(w);
            }
        }
        list
    })
}

/// The switcher picked `w`. A managed window gets COSMIC's activate (its
/// workspace, restored, focused); anything else is restored and focused.
pub fn activate(w: HWND) {
    if !unsafe { IsWindow(Some(w)) }.as_bool() {
        refocus();
        return;
    }
    let managed = WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| wm.manages(w)));
    if managed {
        update(|wm| Some(wm.activate(w)));
        return;
    }
    unsafe {
        if IsIconic(w).as_bool() {
            let _ = ShowWindowAsync(w, SW_RESTORE);
        }
    }
    focus(w);
    WM.with_borrow_mut(|wm| wm.as_mut().map(|wm| wm.focused(w)));
}

/// WM_DISPLAYCHANGE: a monitor came or went, or one changed resolution.
pub fn screen_changed() {
    let found = monitors::monitors();
    log(&format!("monitors changed: {}", monitors::describe(&found)));
    monitors::set_modes(&found);
    let places = panel::arrange(&found);
    monitors::set_work_areas(&found, &places);
    let list = screens(&places);
    MONITORS.set(found);
    // Windows has moved what was on a monitor that went away onto another,
    // and those moves aren't ours to animate.
    cut();
    SCREEN_CHANGING.set(true);
    update(|wm| Some(wm.set_screens(list)));
    SCREEN_CHANGING.set(false);
}

/// Windows the Wm still tiles that their app minimized without the shell
/// hearing of it leave the tiling as minimized ones, rather than being
/// restored by `place` and holding a tile: League's client, minimized
/// while a game runs, was restored and measured at its 160x28 stub on every
/// re-tile, and the other tiles split around it (saturn 2026-11-30).
fn minimized_by_app(wm: &mut Wm<HWND>, mut fx: Effects<HWND>) -> Effects<HWND> {
    let iconic: Vec<HWND> = fx
        .place
        .iter()
        .map(|&(w, _)| w)
        .filter(|&w| !fx.restore.contains(&w) && wm.is_shown(w) && unsafe { IsIconic(w) }.as_bool())
        .collect();
    for w in iconic {
        log(&format!("window {:#x}: minimized by its app; out of the tiling", w.0 as usize));
        let m = wm.minimize(w);
        fx.place = m.place;
        if fx.focus == Some(w) {
            fx.focus = m.focus;
        }
    }
    fx
}

/// Gives focus back to the workspace's focused window, e.g. after the
/// launcher is dismissed.
pub fn refocus() {
    update(|wm| Some(Effects { focus: wm.focused_window(), ..Effects::default() }));
}

/// Shows everything this hid and gives back every title bar, so no window
/// is lost or stuck without one if the shell exits.
pub fn release() {
    cut();
    let hidden = WM.with_borrow(|wm| wm.as_ref().map(Wm::hidden).unwrap_or_default());
    for w in hidden {
        show_window(w);
    }
    for w in STRIPPED.take() {
        captions::restore(w);
    }
}

/// The managed window on screen under `p`, if any: over a tab bar, the tab
/// in front.
fn window_under(p: Point) -> Option<HWND> {
    let w = unsafe { GetAncestor(WindowFromPoint(POINT { x: p.x, y: p.y }), GA_ROOT) };
    let w = tabs::front(w).unwrap_or(w);
    WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| wm.is_shown(w))).then_some(w)
}

/// The foreground app has clipped the cursor to less than the desktop
/// (follow::confined).
fn cursor_confined() -> bool {
    let mut clip = RECT::default();
    unsafe { GetClipCursor(&mut clip) }.is_ok() && confined(from_win(clip), desktop_bounds())
}

/// focus_follows_cursor: the pointer moved (keys.rs only says so while
/// it's on). As COSMIC skips it while the pointer is grabbed, nothing
/// happens during a drag or with a button held.
pub fn pointer_moved(p: Point) {
    let Some(ffc) = settings::get().focus_follows_cursor else { return };
    let held = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|&b| unsafe { GetAsyncKeyState(b.0.into()) } < 0);
    if DRAGGING.get().is_some() || MOVING.get() || held {
        return;
    }
    let under = window_under(p);
    if cursor_confined() {
        // Not the user pointing somewhere new: nothing is scheduled, and
        // what was is dropped.
        TimerId::Follow.kill();
        FOLLOW.with_borrow_mut(|f| f.warped(under));
        return;
    }
    let timer = FOLLOW.with_borrow_mut(|f| f.moved(under));
    match timer {
        Timer::Restart => TimerId::Follow.set(ffc.delay_ms.try_into().unwrap_or(u32::MAX)),
        Timer::Cancel => TimerId::Follow.kill(),
        Timer::Leave => {}
    }
}

/// focus_follows_cursor's delay ran out. The launcher and the switcher keep
/// the keyboard while they're up, as COSMIC's keyboard-exclusive layers do.
fn follow_focus() {
    let Some(w) = FOLLOW.with_borrow_mut(Follow::fire) else { return };
    let foreground = unsafe { GetForegroundWindow() };
    if foreground == w || is_ours(pid_of(foreground)) {
        return;
    }
    // Hit-tested again now: the window that was under the pointer when the
    // delay started may have moved or gone over since, and a game may have
    // clipped the cursor in between.
    if cursor().and_then(window_under) != Some(w) || cursor_confined() {
        return;
    }
    update(|wm| wm.is_shown(w).then(|| Effects { focus: Some(w), ..Effects::default() }));
}

pub fn on_timer(id: usize) {
    match TimerId::from_id(id) {
        Some(TimerId::Follow) => {
            TimerId::Follow.kill();
            follow_focus();
        }
        Some(TimerId::Flush) => {
            let held = MOVES.with_borrow_mut(Moves::take_held);
            for (w, to) in held {
                if let Err(e) = set_pos(w, to) {
                    log(&format!("placing {w:?} failed: {e}"));
                }
            }
            if !MOVES.with_borrow(Moves::holding) {
                TimerId::Flush.kill();
            }
        }
        Some(TimerId::Replace) => {
            TimerId::Replace.kill();
            update(|wm| Some(wm.placement()));
        }
        Some(TimerId::Fit) => {
            TimerId::Fit.kill();
            check_fits();
        }
        Some(TimerId::Tabs) => {
            TimerId::Tabs.kill();
            // One that started meanwhile hides them when it settles.
            if !PHASE.get().animating() {
                settle();
                DEFERRED.take();
            }
        }
        None => {}
    }
}

/// Reads back the size each window placed last ended up, and has the Wm
/// letterbox the ones that didn't take their tile (classify::Fit). Only
/// placements are checked, never a check's own result, and a window that
/// fits as it did isn't placed again, so a window that refuses its size
/// gets asked once per tile size, not in a loop.
fn check_fits() {
    restyle_letterboxed();
    let mut later = Vec::new();
    for (w, tries) in CHECKS.take() {
        if !on_screen(w) {
            continue;
        }
        // Mid-drag, the size is the user's; mid-animation, it's settling.
        let busy = MOVING.get() || DRAGGING.get().is_some() || PHASE.get().animating();
        if busy || (tries < FIT_CHECK_TRIES && unhandled(w)) {
            later.push((w, tries.saturating_add(1)));
            continue;
        }
        let seen = if captions::fixed_size(w) { client_frame(w) } else { visible_frame(w) };
        let Some((_, seen)) = seen else { continue };
        let style = captions::own_style(w);
        let mut changed = None;
        update(|wm| {
            let was = wm.fit(w);
            let (fit, fx) = wm.took(w, style, Size::of(seen))?;
            changed = Some((was, fit));
            Some(fx)
        });
        // A letterboxed window asked for a new tile that it refuses at the
        // same size says nothing new; it's logged when it really resizes
        // (League's game had a line on every re-tile, saturn 2026-11-30).
        if let Some((was, fit)) = changed
            && !matches!((was, fit), (Fit::Refused { took: a, style: s, .. }, Fit::Refused { took: b, style: t, .. }) if a == b && s == t)
        {
            log(&format!("window {:#x}: {fit}", w.0 as usize));
        }
    }
    if !later.is_empty() {
        CHECKS.with_borrow_mut(|c| {
            for (w, tries) in later {
                if !c.iter().any(|&(x, _)| x == w) {
                    c.push((w, tries));
                }
            }
        });
        TimerId::Fit.set(FIT_CHECK_MS);
    }
}

/// A move sent to `w` that it hasn't handled: it's still where it was.
fn unhandled(w: HWND) -> bool {
    let now = window_rect(w);
    PENDING.with_borrow(|p| p.iter().any(|&(x, from, to)| x == w && now == Some(from) && from != to))
}

/// A letterboxed window whose app changed its style since it refused its
/// tile is asked for it again (Fit::restyled). Windows says nothing when
/// another process changes a window's style, so this is looked at when
/// the shell would be checking anyway: after a placement's fit check and
/// when a window takes the foreground.
fn restyle_letterboxed() {
    let boxed = WM.with_borrow(|wm| wm.as_ref().map(Wm::letterboxed).unwrap_or_default());
    for w in boxed {
        let style = captions::own_style(w);
        let mut changed = None;
        update(|wm| {
            let (fit, fx) = wm.restyled(w, style)?;
            changed = Some(fit);
            Some(fx)
        });
        if changed.is_some() {
            log(&format!("window {:#x}: its style is {style:#010x} now; asking it for its tile again", w.0 as usize));
        }
    }
}

fn cloaked(w: HWND) -> bool {
    let mut cloak = 0u32;
    let ok = unsafe { DwmGetWindowAttribute(w, DWMWA_CLOAKED, (&raw mut cloak).cast(), size_of::<u32>() as u32) };
    ok.is_ok() && cloak != 0
}

/// Shown, possibly minimized.
fn visible(w: HWND) -> bool {
    unsafe { IsWindowVisible(w) }.as_bool() && !cloaked(w)
}

fn on_screen(w: HWND) -> bool {
    visible(w) && !unsafe { IsIconic(w) }.as_bool()
}

/// What the shell reads off a window itself (classify.rs's Facts), once
/// for both deciding and logging.
struct Seen {
    pid: u32,
    /// 0 for none.
    owner: usize,
    root: bool,
    style: u32,
    ex_style: u32,
    title: String,
    class: String,
}

impl Seen {
    fn read(w: HWND) -> Seen {
        unsafe {
            Seen {
                pid: pid_of(w),
                owner: GetWindow(w, GW_OWNER).map_or(0, |o| o.0 as usize),
                root: GetAncestor(w, GA_ROOT) == w,
                style: GetWindowLongPtrW(w, GWL_STYLE) as u32,
                ex_style: GetWindowLongPtrW(w, GWL_EXSTYLE) as u32,
                title: window_text(w),
                class: class_name(w),
            }
        }
    }

    fn facts(&self) -> Facts<'_> {
        Facts {
            root: self.root,
            owned: self.owner != 0,
            style: self.style,
            ex_style: self.ex_style,
            title: &self.title,
            class: &self.class,
            ours: is_ours(self.pid),
        }
    }
}

/// A window, what its process says, and whether it tiles (classify.rs);
/// the rest float where they open.
struct Judged {
    seen: Seen,
    app: Option<String>,
    verdict: Verdict,
}

fn judge(w: HWND) -> Judged {
    let seen = Seen::read(w);
    let same_level = REACH.get() == Reach::SameLevel;
    let opened = ask_process(seen.pid, |p| (exe_path(p).map(|path| app_id(&path)), same_level && is_elevated(p)));
    let app = opened.as_ref().and_then(|(app, _)| app.clone());
    // As before window rules: without uiAccess, a process the shell can't
    // open is taken to be out of reach too.
    let out_of_reach = same_level && opened.is_none_or(|(_, elevated)| elevated);
    let process = Process { app: app.as_deref(), out_of_reach };
    let verdict = classify(&seen.facts(), &process, &settings::get().tiling_exceptions);
    Judged { seen, app, verdict }
}

/// Of the visible windows, what Windows' Alt+Tab lists (classify.rs).
fn app_window(w: HWND) -> bool {
    visible(w) && Seen::read(w).facts().switchable()
}

pub fn pid_of(w: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
    pid
}

/// Whether `pid` is the shell itself.
fn is_ours(pid: u32) -> bool {
    pid == unsafe { GetCurrentProcessId() }
}

/// `f` on process `pid`, opened for querying and closed after; None if it
/// can't be opened (pid 0, a protected process, or one gone).
pub fn ask_process<T>(pid: u32, f: impl FnOnce(HANDLE) -> T) -> Option<T> {
    if pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let answer = f(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    Some(answer)
}

/// The full path of the process's exe.
pub fn exe_path(process: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

pub fn window_text(w: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(w, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn class_name(w: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(w, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// One line per window the shell sees appear and doesn't already manage,
/// with why it tiled or not, so a window that tiles wrongly can be told
/// apart from one the shell never heard of. Each window once, and again if
/// its title changed: Firefox's untitled dialog at autostart (saturn
/// 2026-11-26) couldn't be told from the log. The pid ties a dialog to a
/// launch line.
fn log_verdict(w: HWND, j: &Judged, transitions: Option<windows::core::Result<()>>) {
    let Judged { seen: Seen { pid, style, ex_style, owner, title, class, .. }, app, verdict, .. } = j;
    if !verdict.worth_logging() || LOGGED.with_borrow_mut(|seen| seen.insert(w.0 as usize, title.clone())).as_ref() == Some(title) {
        return;
    }
    let transitions = match transitions {
        None => String::new(),
        Some(Ok(())) => ", DWM transitions off".into(),
        Some(Err(e)) => format!(", DWM transitions still on ({:#010x})", e.code().0),
    };
    log(&format!(
        "window {:#x}: app {} pid {pid} class {class:?} title {title:?} style {style:#010x} exstyle {ex_style:#010x} owner {owner:#x}: {verdict}{transitions}",
        w.0 as usize,
        app.as_deref().unwrap_or("?"),
    ));
}

/// Turns off DWM's own show/hide transitions on a window the shell is
/// about to tile, and says how that went (None when it doesn't tile). The
/// shell draws COSMIC's animations itself (motion.rs), so Windows' only
/// ever doubled them: with MinAnimate on, the SW_HIDE that settles a slide
/// to an empty workspace played DWM's hide after it, the window flashing
/// back for ~150 ms and shrinking away (Firefox and Discord, saturn
/// 2026-12-12; with this off it's gone the frame after the slide, 3/3).
/// Per window rather than MinAnimate=0, which would also take minimise and
/// maximise animations from every window the shell doesn't manage. An app
/// that recreates its top-level window comes back as a new HWND and is
/// judged, and so set, again.
fn take(w: HWND, j: &Judged) -> Option<windows::core::Result<()>> {
    (j.verdict == Verdict::Tile).then(|| {
        let on = BOOL::from(true);
        unsafe { DwmSetWindowAttribute(w, DWMWA_TRANSITIONS_FORCEDISABLED, (&raw const on).cast(), size_of::<BOOL>() as u32) }
    })
}

fn is_elevated(process: HANDLE) -> bool {
    token_flag(process, TokenElevation)
}

/// A token information class whose answer is a single DWORD flag
/// (TOKEN_ELEVATION is a struct of just one).
fn token_flag(process: HANDLE, class: TOKEN_INFORMATION_CLASS) -> bool {
    const { assert!(size_of::<TOKEN_ELEVATION>() == size_of::<u32>()) };
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut flag = 0u32;
        let mut len = 0;
        let ok = GetTokenInformation(token, class, Some((&raw mut flag).cast::<c_void>()), size_of::<u32>() as u32, &mut len);
        let _ = CloseHandle(token);
        ok.is_ok() && flag != 0
    }
}

/// The process's mandatory integrity level (0x2000 medium, 0x3000 high)
/// and whether its token has uiAccess, for the log: whether what the shell
/// starts inherits the shell's uiAccess token, which a second Firefox
/// reaching the first one's remote window could depend on (UIPI).
pub fn token_summary(process: HANDLE) -> String {
    let ui_access = token_flag(process, TokenUIAccess) as u8;
    let level = unsafe {
        let mut token = HANDLE::default();
        let mut level = None;
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok() {
            let mut buf = [0u64; 16];
            let mut len = 0;
            if GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), size_of_val(&buf) as u32, &mut len).is_ok() {
                let label = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
                let sid = label.Label.Sid;
                let n = *GetSidSubAuthorityCount(sid);
                level = n.checked_sub(1).map(|last| *GetSidSubAuthority(sid, last.into()));
            }
            let _ = CloseHandle(token);
        }
        level
    };
    match level {
        Some(l) => format!("integrity {l:#x}, uiAccess {ui_access}"),
        None => format!("integrity ?, uiAccess {ui_access}"),
    }
}

fn apply(fx: Effects<HWND>) {
    let animating = animate(fx.pace, &fx.activated);
    unsafe {
        // Async throughout: a hung app must not hang the shell.
        for &w in &fx.show {
            show_window(w);
        }
        // Before placing: placing a minimized window only moves where it
        // would restore to, and restoring after would put it back there.
        for &w in &fx.restore {
            let _ = ShowWindowAsync(w, SW_RESTORE);
        }
        let mut crossed = false;
        for &(w, r) in &fx.place {
            crossed |= visible_frame(w).is_some_and(|(_, now)| monitor_of(now) != monitor_of(r));
            place(w, r);
        }
        if !fx.place.is_empty() {
            CHECKS.with_borrow_mut(|c| {
                c.retain(|&(x, _)| !fx.place.iter().any(|&(w, _)| w == x));
                c.extend(fx.place.iter().map(|&(w, _)| (w, 0)));
            });
            TimerId::Fit.set(FIT_CHECK_MS);
        }
        for &(w, from, to) in &fx.carry {
            if let Some(r) = window_rect(w) {
                move_to(w, to_win(carried(from_win(r), from, to)));
                crossed = true;
            }
        }
        // A Per-Monitor aware app moved onto a monitor with another DPI
        // resizes itself to what WM_DPICHANGED suggests, over where it was
        // put; so it's put there again once it has.
        if crossed {
            TimerId::Replace.set(250);
        }
        let warp = fx.pointer.and_then(|warp| match warp {
            Warp::To(p) => Some(p),
            Warp::Follow(w) => {
                let tile = fx.place.iter().find(|&&(x, _)| x == w).map(|&(_, r)| r);
                Some(tile.or_else(|| visible_frame(w).map(|(_, r)| r))?.centre())
            }
        });
        if let Some(p) = warp {
            let _ = SetCursorPos(p.x, p.y);
            // Not the user pointing at something: focus mustn't follow it.
            let under = window_under(p);
            FOLLOW.with_borrow_mut(|f| f.warped(under));
        }
        if animating {
            // Kept on screen for the overlay to draw, but under everything,
            // so a click mid-animation finds the windows that stay.
            for &w in &fx.hide {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS;
                let _ = SetWindowPos(w, Some(HWND_BOTTOM), 0, 0, 0, 0, flags);
            }
            DEFERRED.with_borrow_mut(|d| d.extend(&fx.hide));
        } else {
            let behind = |w| !fx.show.is_empty() && WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| wm.is_back_tab(w)));
            for &w in &fx.hide {
                if behind(w) {
                    DEFERRED.with_borrow_mut(|d| d.push(w));
                    TimerId::Tabs.set(TAB_LINGER_MS);
                } else {
                    hide_window(w);
                }
            }
        }
        if let Some(w) = fx.focus {
            focus(w);
        }
        if let Some(w) = fx.close {
            let _ = PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn now() -> Duration {
    EPOCH.get().map(|e| e.elapsed()).unwrap_or_default()
}

fn from_win(r: RECT) -> Rect {
    Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

fn to_win(r: Rect) -> RECT {
    RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// Hands the window manager's new state to the animator and, if anything
/// on screen animates, puts the overlay up showing the screen as it is,
/// before anything moves. True while the overlay is up. A drag has it up
/// throughout, with animations off too: it's all that shows the drag.
fn animate(pace: Pace, activated: &[(OutputId, usize)]) -> bool {
    let Some(screens) = WM.with_borrow(|wm| wm.as_ref().map(Wm::screens)) else { return false };
    let at = now();
    let running = PHASE.get().animating();
    let eased = overlay::enabled();
    let dragging = dragging();
    let allowed = PHASE.get() != Phase::Starting && (running || dragging || (eased && !fullscreen_app()));
    let pace = if eased { pace } else { Pace::Instant };
    ANIM.with_borrow_mut(|a| {
        let a = a.get_or_insert_with(|| Animator::new(screens.clone()));
        if allowed {
            a.push(screens, pace, &|p| visible_frame(p.window()?).map(|(_, r)| r), at);
            for (id, to) in activated {
                a.activate(id, *to, at);
            }
        } else {
            a.rest(screens);
        }
    });
    if !allowed {
        return false;
    }
    let frame = frame(at);
    if !running {
        if !frame.moving && !dragging {
            return false;
        }
        draw(&frame);
        overlay::show(desktop_bounds());
        let shown = now();
        ANIM.with_borrow_mut(|a| a.as_mut().map(|a| a.restart(at, shown)));
    }
    PHASE.set(Phase::Running);
    true
}

/// A tile is being dragged and there's an overlay to draw that on.
fn dragging() -> bool {
    !overlay::window().is_invalid() && WM.with_borrow(|wm| wm.as_ref().is_some_and(Wm::dragging))
}

/// The dragged window where it's drawn: as far from where it was as the
/// pointer has gone.
fn dragged() -> Option<(HWND, Rect)> {
    let Some(Dragging::Tile { w, from, start }) = DRAGGING.get().filter(|_| dragging()) else { return None };
    Some((w, shifted(from_win(start), from, cursor()?)))
}

/// A game in exclusive fullscreen, or any other app's window covering the
/// whole screen: the overlay mustn't go over those, or slow them down.
fn fullscreen_app() -> bool {
    if unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN) {
        return true;
    }
    let w = unsafe { GetForegroundWindow() };
    if w.is_invalid() || WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| wm.manages(w))) || !on_screen(w) {
        return false;
    }
    let pid = pid_of(w);
    let s = monitor_rect(w);
    !is_ours(pid)
        && window_rect(w).is_some_and(|r| r.left <= s.left && r.top <= s.top && r.right >= s.right && r.bottom >= s.bottom)
}

/// The whole of the monitor `w` is on.
fn monitor_rect(w: HWND) -> Rect {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let m = unsafe { MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST) };
    if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        let r = info.rcMonitor;
        Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    } else {
        desktop_bounds()
    }
}

/// Every top-level window, top first.
fn z_order() -> Vec<HWND> {
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM((&raw mut all) as isize));
    }
    all
}

/// The window's rect, and the part of it you see (Windows 10+ windows have
/// invisible resize borders), on screen.
fn visible_frame(w: HWND) -> Option<(RECT, Rect)> {
    let outer = window_rect(w)?;
    let mut v = RECT::default();
    // Right after the shell takes a title bar, DWM can still report the
    // borders that went with it; placing by those left the window that much
    // bigger than its tile, and the fit check letterboxed it (Firefox and
    // League, saturn 2026-11-28: asked for 2559x1438, took 2573x1445).
    let ok = captions::has_frame(w)
        && unsafe { DwmGetWindowAttribute(w, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut v).cast(), size_of::<RECT>() as u32) }.is_ok();
    let v = if ok { v } else { outer };
    Some((outer, Rect { left: v.left, top: v.top, right: v.right, bottom: v.bottom }))
}

/// The window's rect and its client area, on screen: what a window
/// without a sizing border is placed and measured by.
fn client_frame(w: HWND) -> Option<(RECT, Rect)> {
    let outer = window_rect(w)?;
    let c = captions::client_on_screen(w)?;
    Some((outer, Rect { left: c.left, top: c.top, right: c.right, bottom: c.bottom }))
}

/// Whether every window placed has moved: COSMIC holds a tiling change back
/// (its TilingBlocker) until the apps have acked and drawn a buffer at their
/// new sizes, or 500 ms. Windows says nothing about when another process
/// has repainted, so a window counts as done once it's handled the move:
/// it's left where it was (an app with a minimum size may not end up
/// exactly where it was put), or it's gone.
fn settled() -> bool {
    PENDING.with_borrow_mut(|p| {
        p.retain(|&(w, from, to)| match window_rect(w) {
            Some(now) => now == from && now != to && unsafe { IsWindowVisible(w).as_bool() },
            None => false,
        });
        p.is_empty()
    })
}

fn frame(at: Duration) -> Scene<Part<HWND>> {
    let z = z_order();
    let floating = |id: &OutputId, i: usize| {
        let mut free = WM.with_borrow(|wm| wm.as_ref().map(|wm| wm.floating(id, i)).unwrap_or_default());
        free.retain(|&w| on_screen(w));
        free.sort_by_key(|w| z.iter().position(|x| x == w));
        free.into_iter().filter_map(|w| Some((Part::Window(w), visible_frame(w)?.1))).collect()
    };
    let settled = settled();
    ANIM.with_borrow_mut(|a| a.as_mut().map(|a| a.frame(at, settled, &floating))).unwrap_or(Scene { layers: Vec::new(), moving: false })
}

/// The overlay's picture: windows the shell doesn't manage (dialogs, the
/// launcher) where they are, on top as they'd be; under them, the animation,
/// each monitor's kept to that monitor. The overlay covers every monitor,
/// so screen coordinates are taken back to its corner. A dragged tile is on
/// top of it all. The drop preview is over the overlay itself, and tab bars
/// move with their stacks, so neither is one of the unmanaged windows.
fn draw(frame: &Scene<Part<HWND>>) {
    let overlay = overlay::window();
    let bounds = desktop_bounds();
    let mut scene: Vec<(HWND, Rect, f64, Option<Rect>)> = Vec::new();
    scene.extend(dragged().map(|(w, at)| (w, at, 1.0, None)));
    for w in z_order() {
        let managed = WM.with_borrow(|wm| wm.as_ref().is_some_and(|wm| wm.manages(w)));
        let ours = w == overlay || w == preview::window() || tabs::front(w).is_some();
        if !ours && !managed && on_screen(w)
            && let Some((_, r)) = visible_frame(w)
        {
            scene.push((w, r, 1.0, None));
        }
    }
    for layer in &frame.layers {
        scene.extend(layer.sprites.iter().filter_map(|s| {
            let window = match s.window {
                Part::Window(w) | Part::Tab(w, _) => w,
                Part::Bar(stack) => tabs::window(stack)?,
            };
            Some((window, s.rect, s.alpha, Some(layer.clip)))
        }));
    }
    let looks: Vec<(HWND, Look)> = scene
        .into_iter()
        .rev()
        .filter_map(|(w, at, alpha, clip)| {
            // A closed window has nothing left to draw, as in COSMIC.
            let (outer, seen) = visible_frame(w)?;
            let source = RECT {
                left: seen.left - outer.left,
                top: seen.top - outer.top,
                right: seen.right - outer.left,
                bottom: seen.bottom - outer.top,
            };
            let (at, source) = match clip {
                Some(clip) => clipped(at, from_win(source), clip).map(|(at, source)| (at, to_win(source)))?,
                None => (at, source),
            };
            let at = Rect { left: at.left - bounds.left, top: at.top - bounds.top, right: at.right - bounds.left, bottom: at.bottom - bounds.top };
            Some((w, Look { at, alpha, source }))
        })
        .collect();
    overlay::draw(&looks);
}

/// The pacing thread's tick: one composited frame went by.
pub fn on_frame() {
    overlay::frame_taken();
    let phase = PHASE.get();
    if !phase.animating() {
        return;
    }
    let at = now();
    let frame = frame(at);
    draw(&frame);
    if frame.moving || dragging() {
        PHASE.set(Phase::Running);
        return;
    }
    match phase {
        Phase::Running => {
            settle();
            if DEFERRED.with_borrow(Vec::is_empty) {
                finish();
            } else {
                PHASE.set(Phase::Settling { until: at + SETTLE });
            }
        }
        Phase::Settling { until } => {
            let hidden = DEFERRED.with_borrow(|d| d.iter().all(|&w| unsafe { !IsWindowVisible(w).as_bool() }));
            if hidden || at >= until {
                finish();
            }
        }
        Phase::Starting | Phase::Idle => {}
    }
}

/// Hides what slid or faded out, unless it's back on screen meanwhile (a
/// quick switch back to its workspace).
fn settle() {
    let gone: Vec<HWND> = DEFERRED.take();
    let gone: Vec<HWND> = WM.with_borrow(|wm| {
        let Some(wm) = wm else { return Vec::new() };
        gone.into_iter().filter(|&w| wm.manages(w) && !wm.is_shown(w)).collect()
    });
    for &w in &gone {
        hide_window(w);
    }
    // A click mid-slide can land on a window that was leaving.
    let clicked_away = gone.contains(&unsafe { GetForegroundWindow() });
    DEFERRED.set(gone);
    if clicked_away {
        refocus();
    }
}

fn finish() {
    if PHASE.get() == Phase::Running {
        settle();
    }
    PHASE.set(Phase::Idle);
    DEFERRED.take();
    overlay::hide();
    sync_tabs();
    sync_hint();
}

/// Stops everything where it ends up, at once.
fn cut() {
    let state = WM.with_borrow(|wm| wm.as_ref().map(Wm::screens));
    ANIM.with_borrow_mut(|a| {
        if let (Some(a), Some(screens)) = (a, state) {
            a.rest(screens);
        }
    });
    if PHASE.get().animating() {
        finish();
    }
}

/// Moves `w` so its visible frame fills `r`. Windows 10+ windows have
/// invisible resize borders outside what you see, which SetWindowPos
/// counts, so they're added back on.
fn place(w: HWND, r: Rect) {
    unsafe {
        if IsZoomed(w).as_bool() {
            let _ = ShowWindowAsync(w, SW_RESTORE);
        }
        // Windows minimizes the windows that were on a monitor that goes
        // away, hidden ones included, without the shell hearing of it; the
        // tiling still has them, and placing a minimized window only moves
        // its stub. Not activated: focus is the Wm's to give.
        if IsIconic(w).as_bool() {
            let _ = ShowWindowAsync(w, SW_SHOWNOACTIVATE);
        }
        let fixed = captions::fixed_size(w);
        let (mut outer, mut visible) = (RECT::default(), Rect { left: 0, top: 0, right: 0, bottom: 0 });
        let (mut l, mut t, mut rr, mut b) = (0, 0, 0, 0);
        if let Some((o, v)) = if fixed { client_frame(w) } else { visible_frame(w) } {
            (outer, visible) = (o, v);
            (l, t, rr, b) = (v.left - o.left, v.top - o.top, o.right - v.right, o.bottom - v.bottom);
        }
        // Only moved, never resized (captions::fixed_size), and by its
        // client area, which is what a game renders and maps the pointer
        // to: that's centred where it's put, kept on the monitor, and the
        // title bar it keeps (captions::strip) may hang off the tile or
        // the monitor. The fit check then has the tiling letterbox it.
        let r = if fixed && visible.width() > 0 { letterboxed(r, Size::of(visible), monitor_around(r)) } else { r };
        let to = RECT { left: r.left - l, top: r.top - t, right: r.right + rr, bottom: r.bottom + b };
        if outer != to {
            PENDING.with_borrow_mut(|p| {
                p.retain(|&(x, ..)| x != w);
                p.push((w, outer, to));
            });
        }
        if let Err(e) = set_pos(w, to) {
            log(&format!("placing {w:?} failed: {e}"));
        }
    }
}

/// SetWindowPos, async, one move in flight per window (throttle.rs).
fn set_pos(w: HWND, to: RECT) -> windows::core::Result<()> {
    let ask = MOVES.with_borrow_mut(|m| m.ask(w, to, Instant::now(), || window_rect(w)));
    if ask == Ask::Hold {
        TimerId::Flush.set(8);
        return Ok(());
    }
    let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS;
    unsafe { SetWindowPos(w, None, to.left, to.top, to.right - to.left, to.bottom - to.top, flags) }
}

/// Windows only lets the process that got the last input take the
/// foreground. The keys came through our hook but went to someone else,
/// so send ourselves an empty input first.
pub fn focus(w: HWND) {
    unsafe {
        let nudge = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
        SendInput(&[nudge], size_of::<INPUT>() as i32);
        if !SetForegroundWindow(w).as_bool() {
            log(&format!("focusing {w:?} failed"));
        }
    }
}

fn window_rect(w: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(w, &mut r) }.ok().map(|()| r)
}

fn move_to(w: HWND, r: RECT) {
    PENDING.with_borrow_mut(|p| p.retain(|&(x, ..)| x != w));
    let _ = set_pos(w, r);
}

/// COSMIC's Super+drag: left moves the window under the pointer, right
/// resizes it from the corner nearest the pointer. A tile picked up with
/// left follows the pointer and drops back into the tiling where it's let
/// go; a tile resized with right moves the edge between it and its
/// neighbour on that side.
pub fn drag(d: Drag) {
    match d {
        Drag::Start(button, at) => {
            let Some(w) = window_under(at) else { return };
            let Some(grab) = WM.with_borrow_mut(|wm| wm.as_mut().and_then(|wm| wm.grab(w))) else { return };
            let Some(start) = window_rect(w) else { return };
            // Whatever animates ends first: the drag is drawn from there.
            cut();
            focus(w);
            let centre = Point { x: (start.left + start.right) / 2, y: (start.top + start.bottom) / 2 };
            let corner = [
                if at.x < centre.x { Direction::Left } else { Direction::Right },
                if at.y < centre.y { Direction::Up } else { Direction::Down },
            ];
            let state = |f: &dyn Fn(&mut Wm<HWND>) -> bool| WM.with_borrow_mut(|wm| wm.as_mut().is_some_and(f));
            let dragging = match (button, grab) {
                (Button::Left, Grab::Tiled) => state(&|wm| wm.lift(w)).then_some(Dragging::Tile { w, from: at, start }),
                (Button::Left, Grab::Free) => Some(Dragging::Float { w, from: at, start }),
                (Button::Right, Grab::Tiled) => state(&|wm| wm.grab_split(w, corner, at)).then_some(Dragging::Split),
                (Button::Right, Grab::Free) => Some(Dragging::FloatCorner { w, from: at, start, corner }),
            };
            DRAGGING.set(dragging);
            if let Some(Dragging::Tile { .. }) = dragging {
                animate(Pace::Animated, &[]);
                sync_marker();
            }
            sync_hint();
        }
        Drag::Move(to) => match DRAGGING.get() {
            Some(Dragging::Tile { .. }) => {
                let at = now().as_millis() as u64;
                let carried = WM.with_borrow_mut(|wm| wm.as_mut().map(|wm| wm.carry(to, at)));
                if carried == Some(Carried::Preview) {
                    animate(Pace::Animated, &[]);
                    sync_marker();
                }
            }
            Some(Dragging::Split) => update(|wm| match wm.carry(to, 0) {
                Carried::Moved(fx) => Some(fx),
                Carried::Nothing | Carried::Preview => None,
            }),
            Some(Dragging::Float { w, from, start }) => move_to(w, to_win(shifted(from_win(start), from, to))),
            Some(Dragging::FloatCorner { w, from, start, corner }) => {
                let min = scaled_at(100, dpi_at(to));
                move_to(w, to_win(corner_resized(from_win(start), corner, from, to, min)));
            }
            None => {}
        },
        Drag::End(at) => {
            match DRAGGING.take() {
                Some(Dragging::Tile { w, from, start }) => {
                    ANIM.with_borrow_mut(|a| a.as_mut().map(|a| a.forget(w)));
                    let mut floated = Vec::new();
                    update(|wm| {
                        let (fx, free) = wm.put_down();
                        floated = free;
                        Some(fx)
                    });
                    for w in floated {
                        move_to(w, to_win(shifted(from_win(start), from, at)));
                    }
                }
                Some(Dragging::Split) => {
                    WM.with_borrow_mut(|wm| wm.as_mut().map(Wm::put_down));
                }
                Some(Dragging::Float { .. } | Dragging::FloatCorner { .. }) | None => {}
            }
            sync_hint();
        }
    }
}

/// Tab `w` was pulled out of its bar, the pointer now at `at`: from here
/// it's dragged as with Super+left, until the button comes up.
pub fn drag_tab(w: HWND, at: Point) {
    // Where the stack is, which a tab that was behind may never have been.
    let place = WM.with_borrow(|wm| {
        let bars = wm.as_ref()?.bars();
        Some(bars.iter().find(|b| b.tabs.contains(&w))?.active)
    });
    let Some(start) = place.and_then(window_rect) else { return };
    if DRAGGING.get().is_some() || !keys::adopt_drag() {
        return;
    }
    cut();
    // Before the update, whose first frame draws it.
    DRAGGING.set(Some(Dragging::Tile { w, from: at, start }));
    update(|wm| wm.lift_tab(w));
    if !WM.with_borrow(|wm| wm.as_ref().is_some_and(Wm::dragging)) {
        DRAGGING.set(None);
    }
}

/// Tiled windows go without a title bar: the tiling is where they are, so
/// there's nothing to drag, and Super+Q closes them. Windows leaving the
/// tiling get theirs back. Taking or giving one back changes the window's
/// invisible borders, which `place` reads from DWM, and that only catches
/// up once the window has handled the change; so everything is placed again
/// a moment later.
fn sync_captions() {
    let tiled = WM.with_borrow(|wm| wm.as_ref().map(Wm::tiled).unwrap_or_default());
    let mut changed = false;
    for &w in &tiled {
        if captions::strip(w) {
            STRIPPED.with_borrow_mut(|s| s.push(w));
            changed = true;
        }
    }
    let gone: Vec<HWND> = STRIPPED.with_borrow_mut(|s| {
        let (keep, gone) = s.iter().partition(|w| tiled.contains(w));
        *s = keep;
        gone
    });
    for w in gone {
        changed |= captions::restore(w);
    }
    if changed {
        TimerId::Replace.set(250);
    }
}
