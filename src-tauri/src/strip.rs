//! Floating strip: a small always-on-top window with the track, shown while
//! the full player isn't the active window.
//!
//! The player decides when it's needed and sends it what to draw as events.
//! The page is the stream widget's (overlay.html). The window never takes the
//! keyboard focus, so it can appear while the user types somewhere else.

use crate::yandex::{err, R};
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub const LABEL: &str = "strip";
/// Gap to the screen's edges in the default place.
const MARGIN: f64 = 24.0;

fn window(app: &AppHandle, w: f64, h: f64) -> R<WebviewWindow> {
    if let Some(win) = app.get_webview_window(LABEL) {
        return Ok(win);
    }
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("overlay.html".into()))
        .title("YandexAmp")
        .inner_size(w, h)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .focused(false)
        .focusable(false)
        .accept_first_mouse(true)
        .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
        .build()
        .map_err(err)
}

/// The saved place, if it's still on some screen; else the bottom right corner
/// of the player's screen.
fn place(app: &AppHandle, w: f64, h: f64, saved: Option<(i32, i32)>) -> Option<PhysicalPosition<i32>> {
    let main = app.get_webview_window("main")?;
    if let Some((x, y)) = saved {
        for m in main.available_monitors().ok()? {
            let (p, s, k) = (m.position(), m.size(), m.scale_factor());
            let (pw, ph) = ((w * k) as i32, (h * k) as i32);
            let (right, bottom) = (p.x + s.width as i32, p.y + s.height as i32);
            if (p.x..right).contains(&(x + pw / 2)) && (p.y..bottom).contains(&(y + ph / 2)) {
                // A bigger strip than last time mustn't hang over the edge
                return Some(PhysicalPosition::new(
                    x.min(right - pw).max(p.x),
                    y.min(bottom - ph).max(p.y),
                ));
            }
        }
    }
    let m = main.current_monitor().ok().flatten().or(main.primary_monitor().ok().flatten())?;
    let (a, k) = (m.work_area(), m.scale_factor());
    Some(PhysicalPosition::new(
        a.position.x + a.size.width as i32 - ((w + MARGIN) * k) as i32,
        a.position.y + a.size.height as i32 - ((h + MARGIN) * k) as i32,
    ))
}

pub fn show(app: &AppHandle, w: f64, h: f64, saved: Option<(i32, i32)>) -> R<()> {
    let win = window(app, w, h)?;
    // Place first: the size depends on that screen's scale
    if let Some(p) = place(app, w, h, saved) {
        win.set_position(p).map_err(err)?;
    }
    win.set_size(LogicalSize::new(w, h)).map_err(err)?;
    set_shown(&win, true)
}

pub fn hide(app: &AppHandle) -> R<()> {
    match app.get_webview_window(LABEL) {
        Some(win) => set_shown(&win, false),
        None => Ok(()),
    }
}

/// Moves the window with the mouse until the button is released.
///
/// Windows doesn't redraw a window that can't be activated during the system's
/// own drag, so there it simply follows the cursor.
#[cfg(windows)]
pub fn drag(win: &WebviewWindow) -> R<()> {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(key: i32) -> i16;
        fn GetCursorPos(point: *mut [i32; 2]) -> i32;
        fn SetWindowPos(hwnd: *mut c_void, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    }
    // SAFETY: plain calls; the point is a valid pair of ints (Win32 POINT)
    let cursor = || unsafe {
        let mut p = [0i32; 2];
        (GetCursorPos(&mut p) != 0).then_some(p)
    };
    // Either button: the state is physical, and the mouse may be left-handed
    let pressed = || unsafe { GetAsyncKeyState(1) < 0 || GetAsyncKeyState(2) < 0 };
    let hwnd = win.hwnd().map_err(err)?.0 as isize;
    let start = win.outer_position().map_err(err)?;
    let Some(from) = cursor() else { return Ok(()) };
    std::thread::spawn(move || {
        let mut last = from;
        while pressed() {
            if let Some(p) = cursor().filter(|p| *p != last) {
                last = p;
                let (x, y) = (start.x + p[0] - from[0], start.y + p[1] - from[1]);
                // NOSIZE | NOZORDER | NOACTIVATE
                unsafe { SetWindowPos(hwnd as *mut c_void, 0, x, y, 0, 0, 0x1 | 0x4 | 0x10) };
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    });
    Ok(())
}

#[cfg(not(windows))]
pub fn drag(win: &WebviewWindow) -> R<()> {
    win.start_dragging().map_err(err)
}

// Tauri's own show() activates the window, so the system is asked directly.

#[cfg(windows)]
fn set_shown(win: &WebviewWindow, on: bool) -> R<()> {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(hwnd: *mut c_void, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    }
    const TOPMOST: isize = -1;
    // NOSIZE | NOMOVE | NOACTIVATE, plus SHOWWINDOW or HIDEWINDOW
    let flags = 0x1 | 0x2 | 0x10 | if on { 0x40 } else { 0x80 };
    let hwnd = win.hwnd().map_err(err)?.0 as isize;
    win.run_on_main_thread(move || {
        // SAFETY: plain call; a window that is already gone only makes it fail
        unsafe { SetWindowPos(hwnd as *mut c_void, TOPMOST, 0, 0, 0, 0, flags) };
    })
    .map_err(err)
}

#[cfg(target_os = "macos")]
fn set_shown(win: &WebviewWindow, on: bool) -> R<()> {
    let w = win.clone();
    win.run_on_main_thread(move || {
        let Ok(ptr) = w.ns_window() else { return };
        // SAFETY: Tauri returns the live NSWindow behind this handle
        let ns: &objc2_app_kit::NSWindow = unsafe { &*ptr.cast() };
        if on {
            ns.orderFrontRegardless();
            keep_app_inactive(ns);
        } else {
            ns.orderOut(None);
        }
    })
    .map_err(err)
}

/// A click on any window activates its app on macOS. That would focus the player
/// and hide the strip before it could be dragged or double-clicked.
///
/// AppKit offers the opposite only to NSPanel; for other windows there's a
/// private method (Chromium uses it too). Without it the click just activates.
#[cfg(target_os = "macos")]
fn keep_app_inactive(ns: &objc2_app_kit::NSWindow) {
    use objc2::{msg_send, runtime::NSObjectProtocol, sel};
    if ns.respondsToSelector(sel!(_setPreventsActivation:)) {
        // SAFETY: the method exists, takes one BOOL and returns nothing
        let _: () = unsafe { msg_send![ns, _setPreventsActivation: true] };
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn set_shown(win: &WebviewWindow, on: bool) -> R<()> {
    if on { win.show() } else { win.hide() }.map_err(err)
}
