//! What wry leaves out of its macOS web view.
//!
//! [`complete`] fills the gaps in wry's own Objective-C classes at run time,
//! so every window gets them:
//!
//! - **The proxy's certificate.** Only the navigation delegate can have WebKit
//!   accept it. See [`crate::challenge`].
//! - **Page dialogs.** wry's UI delegate has none, so `alert()` shows nothing,
//!   `confirm()` is always false and `prompt()` always null.
//! - **`window.close()` and `window.focus()`.** The same delegate ignores them.
//!   A link that reuses a window, with `target="name"`, needs the second one,
//!   or the page changes somewhere behind the window it was clicked in.
//! - **`screenX` and `outerWidth`.** Without an answer from the delegate they
//!   are 0, and a page that centres a login window over itself puts it in a
//!   corner of the screen.
//! - **Drag and drop.** Every window is built with
//!   `disable_drag_drop_handler()`, so pages receive the HTML5 drag events.
//!   wry's `WKWebView` subclass still overrides `draggingUpdated:` and answers
//!   "copy" where WebKit answered "not here". AppKit then delivers the drop
//!   anyway and WebKit loads the dropped file or link in place of the page.
//! - **Downloads.** See [`crate::downloads`].
//!
//! All of it still applies to wry's dev branch as of December 2026. Windows
//! needs none of this: WebView2 has its own dialogs, closes windows, and opens
//! an unhandled drop in a new tab.

use std::sync::Once;

use block2::Block;
use objc2::runtime::{AnyObject, Bool, Sel};
use objc2::{class, sel, MainThreadOnly};
use objc2_app_kit::NSTextField;
use objc2_foundation::{ns_string, NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{WKFrameInfo, WKWebView};
use tauri::{Manager, WebviewWindow};

use crate::{alert, challenge, downloads, objc};

/// Fill the gaps. Call it for every new window: the first call changes the
/// classes, which later windows share.
pub(crate) fn complete(window: &WebviewWindow) -> tauri::Result<()> {
    static FIRST_WINDOW: Once = Once::new();
    let app = window.app_handle().clone();
    window.with_webview(move |webview| {
        FIRST_WINDOW.call_once(|| {
            // SAFETY: `inner()` is this window's live WKWebView, and Tauri
            // runs the closure on the main thread.
            let view = unsafe { &*webview.inner().cast::<WKWebView>() };
            downloads::take_over(&app, view);
            complete_navigation_delegate(view);
            complete_ui_delegate(view);
            use_webkit_drag_handling(view);
        });
    })
}

/// Without this, the proxy could not answer for any https site. Comes after
/// everything else that adds methods to the delegate.
fn complete_navigation_delegate(view: &WKWebView) {
    // SAFETY: read and set back on the main thread. The function has the
    // signature of the protocol's method, and the type string says the same.
    unsafe {
        let Some(delegate) = view.navigationDelegate() else {
            return;
        };
        let object: &AnyObject = (*delegate).as_ref();
        objc::set_method(
            object.class(),
            sel!(webView:didReceiveAuthenticationChallenge:completionHandler:),
            challenge::from_page as *const (),
            c"v@:@@@?",
        );
        // WebKit asks a delegate what it implements only when it is set.
        view.setNavigationDelegate(Some(&delegate));
    }
}

/// Give wry's UI delegate the methods it lacks, unless it has its own by now.
fn complete_ui_delegate(view: &WKWebView) {
    // SAFETY: read and set back on the main thread.
    let Some(delegate) = (unsafe { view.UIDelegate() }) else {
        return;
    };
    let object: &AnyObject = (*delegate).as_ref();
    let class = object.class();
    // SAFETY: each function takes what WebKit passes to its selector, and the
    // type strings say the same.
    unsafe {
        objc::add_method(
            class,
            sel!(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:),
            run_alert as *const (),
            c"v@:@@@@?",
        );
        objc::add_method(
            class,
            sel!(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:),
            run_confirm as *const (),
            c"v@:@@@@?",
        );
        objc::add_method(
            class,
            sel!(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:),
            run_prompt as *const (),
            c"v@:@@@@@?",
        );
        objc::add_method(
            class,
            sel!(webViewDidClose:),
            did_close as *const (),
            c"v@:@",
        );
        // These two are not in the public protocol; WebKit has no other way to
        // ask for them.
        objc::add_method(class, sel!(_focusWebView:), focus as *const (), c"v@:@");
        objc::add_method(
            class,
            sel!(_webView:getWindowFrameWithCompletionHandler:),
            window_frame as *const (),
            c"v@:@@?",
        );
        // WebKit asks a delegate what it implements only when it is set.
        view.setUIDelegate(Some(&delegate));
    }
}

extern "C-unwind" fn run_alert(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    message: &NSString,
    frame: &WKFrameInfo,
    done: &Block<dyn Fn()>,
) {
    let done = done.copy();
    show_dialog(view, frame, message, false, None, move |_| done.call(()));
}

extern "C-unwind" fn run_confirm(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    message: &NSString,
    frame: &WKFrameInfo,
    done: &Block<dyn Fn(Bool)>,
) {
    let done = done.copy();
    show_dialog(view, frame, message, true, None, move |ok| {
        done.call((Bool::new(ok),));
    });
}

extern "C-unwind" fn run_prompt(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    message: &NSString,
    default: Option<&NSString>,
    frame: &WKFrameInfo,
    done: &Block<dyn Fn(*const NSString)>,
) {
    let done = done.copy();
    let frame_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 24.0));
    let field = NSTextField::initWithFrame(NSTextField::alloc(view.mtm()), frame_rect);
    field.setStringValue(default.unwrap_or(ns_string!("")));
    let input = field.clone();
    show_dialog(view, frame, message, true, Some(&field), move |ok| {
        let answer = ok.then(|| input.stringValue());
        done.call((answer
            .as_deref()
            .map_or(std::ptr::null(), std::ptr::from_ref),));
    });
}

/// The page called `window.close()`. WebKit asks only for windows a page may
/// close: those a script opened, and those with nothing to go back to.
extern "C-unwind" fn did_close(_: &AnyObject, _: Sel, view: &WKWebView) {
    if let Some(window) = view.window() {
        window.performClose(None);
    }
}

/// A page wants a window it opened in front. WebKit asks only when that page
/// may do so.
extern "C-unwind" fn focus(_: &AnyObject, _: Sel, view: &WKWebView) {
    if let Some(window) = view.window() {
        window.makeKeyAndOrderFront(None);
    }
}

/// A page wants to know where its window is.
extern "C-unwind" fn window_frame(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    reply: &Block<dyn Fn(NSRect)>,
) {
    let window = view.window();
    reply.call((window.map_or(NSRect::ZERO, |window| window.frame()),));
}

/// Show a page's message on its window. The page stands still until `answer` is
/// called, with whether OK was pressed.
fn show_dialog(
    view: &WKWebView,
    frame: &WKFrameInfo,
    message: &NSString,
    can_cancel: bool,
    input: Option<&NSTextField>,
    answer: impl FnOnce(bool) + 'static,
) {
    let Some(window) = view.window() else {
        return answer(false);
    };
    // SAFETY: plain getters of live objects.
    let (host, port) = unsafe {
        let origin = frame.securityOrigin();
        (origin.host(), origin.port())
    };

    let title = dialog_title(&host.to_string(), port);
    let buttons: &[&str] = if can_cancel {
        &["OK", "Cancel"]
    } else {
        &["OK"]
    };
    let alert = alert::new(view.mtm(), &title, &shorten(&message.to_string()), buttons);
    if let Some(input) = input {
        alert.setAccessoryView(Some(input));
        alert.window().setInitialFirstResponder(Some(input));
    }
    alert::show_on(&alert, &window, answer);
}

/// Who is talking, so that a page cannot pass its message off as Pouch's.
/// `port` is 0 for the scheme's default port.
fn dialog_title(host: &str, port: isize) -> String {
    match (host, port) {
        ("", _) => "This page says".to_owned(),
        (host, 0) => format!("{host} says"),
        (host, port) => format!("{host}:{port} says"),
    }
}

/// Cut a message that would push the buttons off the screen.
fn shorten(message: &str) -> String {
    const MAX_CHARS: usize = 1000;
    const MAX_LINES: usize = 25;
    let mut lines = 0;
    let end = message
        .char_indices()
        .enumerate()
        .find_map(|(count, (at, character))| {
            lines += usize::from(character == '\n');
            (count == MAX_CHARS || lines == MAX_LINES).then_some(at)
        });
    match end {
        Some(end) => format!("{}\u{2026}", &message[..end]),
        None => message.to_owned(),
    }
}

/// Point wry's `draggingUpdated:` override back at WebKit's original. Without
/// a drag handler the override does nothing else but call `super`.
fn use_webkit_drag_handling(view: &WKWebView) {
    let view: &AnyObject = view.as_ref();
    let selector = sel!(draggingUpdated:);
    // Looked up through the instance: KVO on `title` may have put a runtime
    // subclass between the object and wry's class.
    let current = view.class().instance_method(selector);
    let webkit = class!(WKWebView).instance_method(selector);
    if let (Some(current), Some(webkit)) = (current, webkit) {
        // SAFETY: both methods implement the same selector of the same
        // protocol, so their signatures are identical.
        unsafe { current.set_implementation(webkit.implementation()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_names_its_origin() {
        assert_eq!(dialog_title("example.com", 0), "example.com says");
        assert_eq!(dialog_title("localhost", 3000), "localhost:3000 says");
        assert_eq!(dialog_title("", 0), "This page says");
    }

    #[test]
    fn long_messages_are_cut_by_characters_and_by_lines() {
        assert_eq!(shorten("Delete it?\nReally?"), "Delete it?\nReally?");
        let long = "é".repeat(1001);
        assert_eq!(shorten(&long), format!("{}\u{2026}", "é".repeat(1000)));
        assert_eq!(shorten(&"é".repeat(1000)), "é".repeat(1000));
        let tall = shorten(&"a\n".repeat(100));
        assert_eq!(tall.lines().count(), 25);
        assert!(tall.ends_with("a\u{2026}"));
    }
}
