//! What a browser does with a page, for the menu bar and the titlebar (macOS).
//! On Windows, WebView2 has keys of its own for all of it.

use std::collections::BTreeMap;

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSPrintInfo, NSPrintOperation, NSTextFinderAction};
use objc2_web_kit::WKWebView;
use tauri::{AppHandle, Manager, WebviewWindow};
use url::Url;

use crate::hook::renewal;
use crate::{find, storage};

/// What the user can do with the page in a window.
#[derive(Clone, Copy)]
pub(crate) enum Action {
    /// Files that were changed in `overrides/` and `inject/` count from here on.
    Reload,
    /// The same, but the site has to send again what the user has not changed.
    ReloadFromOrigin,
    Back,
    Forward,
    Zoom(Zoom),
    Print,
    Find,
    FindNext,
    FindPrevious,
}

#[derive(Clone, Copy)]
pub(crate) enum Zoom {
    In,
    Out,
    Reset,
}

/// Do `action` with the page in `window`.
pub(crate) fn act(window: &WebviewWindow, action: Action) {
    let (app, label) = (window.app_handle().clone(), window.label().to_owned());
    let result = window.with_webview(move |webview| {
        // SAFETY: `inner()` is this window's live WKWebView, and Tauri runs the
        // closure on the main thread.
        let view = unsafe { &*webview.inner().cast::<WKWebView>() };
        let sender: Option<&AnyObject> = None;
        let find = |action| find::act(&label, view, action);
        // SAFETY: actions of a live web view, on the main thread.
        unsafe {
            match action {
                Action::Reload => view.reload_(sender),
                Action::ReloadFromOrigin => {
                    renewal::begin(&label);
                    view.reloadFromOrigin_(sender);
                }
                Action::Back => view.goBack_(sender),
                Action::Forward => view.goForward_(sender),
                Action::Zoom(zoom) => change_zoom(&app, view, zoom),
                Action::Print => print(view, None),
                Action::Find => find(NSTextFinderAction::ShowFindInterface),
                Action::FindNext => find(NSTextFinderAction::NextMatch),
                Action::FindPrevious => find(NSTextFinderAction::PreviousMatch),
            }
        }
    });
    if let Err(e) = result {
        tracing::warn!(target: "hook", "[browse] {}: {e}", window.label());
    }
}

/// Show the print panel for the page in `view`, or for one `frame` of it.
pub(crate) fn print(view: &WKWebView, frame: Option<&AnyObject>) {
    // A page that asks again and again gets one panel at a time.
    let Some(window) = view.window().filter(|w| w.attachedSheet().is_none()) else {
        return;
    };
    let info = NSPrintInfo::sharedPrintInfo();
    // SAFETY: both methods return a new print operation. The second one is not
    // public; it takes the frame that WebKit has passed to its delegate.
    unsafe {
        let operation: Retained<NSPrintOperation> = match frame {
            None => view.printOperationWithPrintInfo(&info),
            Some(frame) => msg_send![view, _printOperationWithPrintInfo: &*info, forFrame: frame],
        };
        // Without a size, the view that prints the pages stays empty.
        if let Some(pages) = operation.view() {
            pages.setFrame(view.bounds());
        }
        operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
            &window,
            None,
            None,
            std::ptr::null_mut(),
        );
    }
}

/// The sizes that a page can have.
const STEPS: [f64; 13] = [
    0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0,
];

/// Where [`crate::storage`] keeps the sizes other than 1, by host.
const SIZES: &str = "zoom";

fn step(size: f64, zoom: Zoom) -> f64 {
    let (first, last) = (STEPS[0], STEPS[STEPS.len() - 1]);
    let mut steps = STEPS.into_iter();
    match zoom {
        Zoom::In => steps.find(|step| *step > size + 0.01).unwrap_or(last),
        Zoom::Out => steps.rfind(|step| *step < size - 0.01).unwrap_or(first),
        Zoom::Reset => 1.0,
    }
}

/// Change the size of the page in `view`, and of the others from the same site.
fn change_zoom(app: &AppHandle, view: &WKWebView, zoom: Zoom) {
    // SAFETY: a plain getter and a plain setter.
    let size = unsafe { step(view.pageZoom(), zoom) };
    unsafe { view.setPageZoom(size) };

    let url = Url::parse(&crate::webkit::address(view)).ok();
    let Some(host) = url.as_ref().and_then(Url::host_str) else {
        return;
    };
    let mut sizes: BTreeMap<String, f64> = storage::get(SIZES).unwrap_or_default();
    match zoom {
        Zoom::Reset => sizes.remove(host),
        _ => sizes.insert(host.to_owned(), size),
    };
    storage::set(SIZES, &sizes);
    for window in app.webview_windows().values() {
        let url = window.url();
        if url.is_ok_and(|url| url.host_str() == Some(host)) {
            set_zoom(window, size);
        }
    }
}

/// Give the page at `url`, which `window` is about to show, the size that the
/// user chose for its site.
pub(crate) fn restore_zoom(window: &WebviewWindow, url: &Url) {
    let sizes: BTreeMap<String, f64> = storage::get(SIZES).unwrap_or_default();
    let size = url.host_str().and_then(|host| sizes.get(host));
    set_zoom(window, size.copied().unwrap_or(1.0));
}

fn set_zoom(window: &WebviewWindow, size: f64) {
    if let Err(e) = window.set_zoom(size) {
        tracing::warn!(target: "hook", "[browse] {} keeps its size: {e}", window.label());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_grows_and_shrinks_in_steps() {
        assert!((step(1.0, Zoom::In) - 1.1).abs() < f64::EPSILON);
        assert!((step(1.1, Zoom::Out) - 1.0).abs() < f64::EPSILON);
        assert!((step(3.0, Zoom::In) - 3.0).abs() < f64::EPSILON);
        assert!((step(0.5, Zoom::Out) - 0.5).abs() < f64::EPSILON);
        assert!((step(2.5, Zoom::Reset) - 1.0).abs() < f64::EPSILON);
        let mut size = STEPS[0];
        for wanted in STEPS {
            assert!((size - wanted).abs() < f64::EPSILON);
            size = step(size, Zoom::In);
        }
    }
}
