//! macOS drag-and-drop: let WebKit, not wry, decide what a page accepts.
//!
//! Every window is built with `disable_drag_drop_handler()`, so pages receive
//! the HTML5 drag events. On macOS that is not enough: wry's `WKWebView`
//! subclass still overrides the `NSDraggingDestination` methods, and in the
//! locked wry 0.55.1 two of those overrides misbehave:
//!
//!   - `draggingUpdated:` answers "copy" where WebKit answered "not here".
//!     AppKit then delivers the drop anyway and WebKit loads the dropped file
//!     or link in place of the current page. Still the case on wry's dev
//!     branch as of December 2026.
//!   - `draggingEntered:` / `performDragOperation:` unwrap the pasteboard's
//!     file list, so a drag source that declares the list without providing
//!     it crashes the app. Fixed in wry 0.57.1.
//!
//! Without a handler the overrides do nothing else but call `super`, so
//! pointing them at WebKit's own implementations loses no behaviour. Windows
//! needs none of this: Chromium opens an unhandled drop in a new tab instead
//! of replacing the page.

use objc2::runtime::AnyObject;
use objc2::{class, sel};
use tauri::WebviewWindow;

/// Replace wry's `NSDraggingDestination` overrides with WebKit's originals.
///
/// Acts on the class, so one call covers every window; repeating it is a
/// no-op, as is calling it once wry stops overriding these methods.
pub(crate) fn use_webkit_drag_handling(window: &WebviewWindow) -> tauri::Result<()> {
    window.with_webview(|webview| {
        // SAFETY: `inner()` is this window's live WKWebView, and Tauri runs
        // the closure on the main thread.
        let view = unsafe { &*webview.inner().cast::<AnyObject>() };
        for selector in [
            sel!(draggingEntered:),
            sel!(draggingUpdated:),
            sel!(draggingExited:),
            sel!(performDragOperation:),
        ] {
            // Looked up through the instance: KVO on `title` may have put a
            // runtime subclass between the object and wry's class.
            let current = view.class().instance_method(selector);
            let webkit = class!(WKWebView).instance_method(selector);
            if let (Some(current), Some(webkit)) = (current, webkit) {
                // SAFETY: both methods implement the same selector of the
                // same protocol, so their signatures are identical.
                unsafe { current.set_implementation(webkit.implementation()) };
            }
        }
    })
}
