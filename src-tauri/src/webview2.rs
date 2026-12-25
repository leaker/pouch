//! What wry leaves out of its web views on Windows.

use tauri::webview::PlatformWebview;
use tauri::{Manager, WebviewWindow};
use tracing::warn;
use webview2_com::WindowCloseRequestedEventHandler;
use windows::core::Result;
use windows::Win32::Foundation::RECT;

/// Close `window` when its page calls `window.close()`. wry only takes the web
/// view out of it, and an empty window would stay.
pub(crate) fn close_with_page(window: &WebviewWindow) {
    let (app, label) = (window.app_handle().clone(), window.label().to_owned());
    let close = move || {
        if let Some(window) = app.get_webview_window(&label) {
            if let Err(e) = window.close() {
                warn!(target: "hook", "[window] {label} stays open: {e}");
            }
        }
    };
    with_view(window, move |view| {
        let handler = WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
            close();
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: called on the UI thread with a live web view.
        unsafe {
            let core = view.controller().CoreWebView2()?;
            core.add_WindowCloseRequested(&handler, &mut token)
        }
    });
}

/// Give the page in a popup the size of its window. WebView2 has moved the page
/// into a finished web view and leaves its size at zero, so that nothing shows,
/// until the bounds of the web view change (seen with runtime 159 under Wine).
pub(crate) fn fit_popup(window: &WebviewWindow) {
    with_view(window, |view| {
        let controller = view.controller();
        let mut bounds = RECT::default();
        // SAFETY: called on the UI thread with a live web view.
        unsafe {
            controller.Bounds(&mut bounds)?;
            controller.SetBounds(RECT {
                bottom: bounds.bottom + 1,
                ..bounds
            })?;
            controller.SetBounds(bounds)
        }
    });
}

/// Run `act` with the web view of `window`. A window without these extras still
/// works, so a failure is logged and no more.
fn with_view(
    window: &WebviewWindow,
    act: impl FnOnce(&PlatformWebview) -> Result<()> + Send + 'static,
) {
    let label = window.label().to_owned();
    let done = window.with_webview(move |view| {
        act(&view).unwrap_or_else(|e| warn!(target: "hook", "[window] {label}: {e}"));
    });
    if let Err(e) = done {
        warn!(target: "hook", "[window] {}: {e}", window.label());
    }
}
