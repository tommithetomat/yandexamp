//! Rounded window corners on macOS.
//!
//! macOS rounds only windows with a native title bar, and ours draws its own.
//! So the window itself becomes see-through and its content is clipped to a
//! rounded shape; the system's shadow follows that shape.

use objc2_app_kit::{NSColor, NSWindow};
use tauri::{Runtime, WebviewWindow};

/// Keep in step with `.mac` in ui/style.css.
const RADIUS: f64 = 12.0;

/// Main thread only (AppKit).
pub fn round_corners<R: Runtime>(window: &WebviewWindow<R>) -> tauri::Result<()> {
    let ptr = window.ns_window()?;
    // SAFETY: Tauri returns the live NSWindow behind this handle
    let ns: &NSWindow = unsafe { &*ptr.cast() };
    ns.setOpaque(false);
    ns.setBackgroundColor(Some(&NSColor::clearColor()));
    if let Some(view) = ns.contentView() {
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            layer.setCornerRadius(RADIUS);
            layer.setMasksToBounds(true);
        }
    }
    ns.invalidateShadow();
    Ok(())
}
