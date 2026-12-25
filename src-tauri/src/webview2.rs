//! What wry leaves out of its web views on Windows.

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::webview::PlatformWebview;
use tauri::{Manager, WebviewWindow};
use tracing::{error, warn};
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2FrameInfo2,
    ICoreWebView2NewWindowRequestedEventArgs as NewWindowArgs,
    ICoreWebView2NewWindowRequestedEventArgs3, COREWEBVIEW2_FRAME_KIND,
    COREWEBVIEW2_FRAME_KIND_MAIN_FRAME, COREWEBVIEW2_KEY_EVENT_KIND,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
};
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, NewWindowRequestedEventHandler,
    ProcessFailedEventHandler, WindowCloseRequestedEventHandler,
};
use windows::core::{Interface, Result, HSTRING, PWSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VIRTUAL_KEY, VK_CONTROL, VK_F5, VK_R, VK_SHIFT,
};

use crate::hook::renewal;
use crate::{dialog, external};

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

/// Let the page of `window` follow a link for another app, such as `mailto:`,
/// although it wants a new window for it: Pouch opens none. WebView2 then asks
/// the user in the name of the page, so a frame, which may be from another site,
/// does not get that.
pub(crate) fn follow_links_to_apps(window: &WebviewWindow) {
    /// # Safety
    ///
    /// Only on the UI thread.
    unsafe fn follow(view: &ICoreWebView2, args: &NewWindowArgs) -> Result<()> {
        let mut url = PWSTR::null();
        args.Uri(&mut url)?;
        let url = Url::parse(&take_pwstr(url));
        let Some(url) = url.ok().filter(external::is_for_an_app) else {
            return Ok(());
        };
        let args: ICoreWebView2NewWindowRequestedEventArgs3 = args.cast()?;
        let frame: ICoreWebView2FrameInfo2 = args.OriginalSourceFrameInfo()?.cast()?;
        let mut kind = COREWEBVIEW2_FRAME_KIND::default();
        frame.FrameKind(&mut kind)?;
        if kind != COREWEBVIEW2_FRAME_KIND_MAIN_FRAME {
            warn!(target: "hook", "[external] refused: a {}: link of a frame", url.scheme());
            return Ok(());
        }
        let code = format!("location.href = {}", serde_json::json!(url.as_str()));
        view.ExecuteScript(&HSTRING::from(code), None)
    }

    with_view(window, |view| {
        let handler = NewWindowRequestedEventHandler::create(Box::new(|view, args| {
            match (view, args) {
                // SAFETY: WebView2 calls its handlers on the UI thread.
                (Some(view), Some(args)) => unsafe { follow(&view, &args) },
                _ => Ok(()),
            }
        }));
        let mut token = 0;
        // SAFETY: called on the UI thread with a live web view.
        unsafe {
            let core = view.controller().CoreWebView2()?;
            core.add_NewWindowRequested(&handler, &mut token)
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

/// Notice when the user reloads the page of `window` without the cache. WebView2
/// does it by itself and tells only which keys were pressed.
pub(crate) fn watch_for_reloads(window: &WebviewWindow) {
    let label = window.label().to_owned();
    with_view(window, move |view| {
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0);
            // SAFETY: WebView2 calls its handlers on the UI thread.
            let (ctrl, shift) = unsafe {
                args.KeyEventKind(&mut kind)?;
                args.VirtualKey(&mut key)?;
                // Negative while the key is down.
                (
                    GetKeyState(VK_CONTROL.0.into()) < 0,
                    GetKeyState(VK_SHIFT.0.into()) < 0,
                )
            };
            let renews = match VIRTUAL_KEY(key as u16) {
                VK_R => ctrl && shift,
                VK_F5 => ctrl || shift,
                _ => false,
            };
            if renews && kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                renewal::begin(&label);
            }
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: called on the UI thread with a live web view.
        unsafe {
            view.controller()
                .add_AcceleratorKeyPressed(&handler, &mut token)
        }
    });
}

/// Offer a restart when the process behind all web views has ended, for example
/// because of the graphics driver. Every window is empty from then on.
pub(crate) fn watch_for_crashes(window: &WebviewWindow) {
    static TOLD: AtomicBool = AtomicBool::new(false);
    let (app, label) = (window.app_handle().clone(), window.label().to_owned());
    with_view(window, move |view| {
        let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            // SAFETY: WebView2 calls its handlers on the UI thread.
            unsafe { args.ProcessFailedKind(&mut kind)? };
            if kind != COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                // WebView2 starts these again, or shows a page that says so.
                warn!(target: "hook", "[window] {label}: a process of WebView2 failed ({})", kind.0);
            } else if !TOLD.swap(true, Ordering::Relaxed) {
                error!(target: "hook", "[window] WebView2 has ended; all windows are empty");
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let restart = dialog::ask(
                        &app,
                        "The pages have stopped",
                        "Microsoft Edge WebView2, which shows the pages, has ended unexpectedly. \
                         Restart Pouch to open them again.",
                        "Restart Pouch",
                        "Quit",
                    );
                    if restart.await {
                        app.restart();
                    }
                    app.exit(0);
                });
            }
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: called on the UI thread with a live web view.
        unsafe {
            let core = view.controller().CoreWebView2()?;
            core.add_ProcessFailed(&handler, &mut token)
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
