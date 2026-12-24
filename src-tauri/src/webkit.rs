//! What wry leaves out of its macOS web view.
//!
//! [`complete`] fills the gaps in wry's own Objective-C classes at run time,
//! so every window gets them. Each one stops doing anything once wry has its
//! own version:
//!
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
//!
//! All of it still applies to wry's dev branch as of December 2026. Windows
//! needs none of this: WebView2 has its own dialogs, closes windows, and opens
//! an unhandled drop in a new tab.

use std::cell::Cell;
use std::ffi::CStr;
use std::sync::Once;

use block2::{Block, RcBlock};
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{class, sel, MainThreadOnly};
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSModalResponse, NSTextField};
use objc2_foundation::{ns_string, NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{WKFrameInfo, WKWebView};
use tauri::WebviewWindow;

/// Fill the gaps. Call it for every new window: the first call changes the
/// classes, which later windows share.
pub(crate) fn complete(window: &WebviewWindow) -> tauri::Result<()> {
    static FIRST_WINDOW: Once = Once::new();
    window.with_webview(|webview| {
        FIRST_WINDOW.call_once(|| {
            // SAFETY: `inner()` is this window's live WKWebView, and Tauri
            // runs the closure on the main thread.
            let view = unsafe { &*webview.inner().cast::<WKWebView>() };
            complete_ui_delegate(view);
            use_webkit_drag_handling(view);
        });
    })
}

/// Give wry's UI delegate the methods it lacks.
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
        add_method(
            class,
            sel!(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:),
            run_alert as *const (),
            c"v@:@@@@?",
        );
        add_method(
            class,
            sel!(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:),
            run_confirm as *const (),
            c"v@:@@@@?",
        );
        add_method(
            class,
            sel!(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:),
            run_prompt as *const (),
            c"v@:@@@@@?",
        );
        add_method(
            class,
            sel!(webViewDidClose:),
            did_close as *const (),
            c"v@:@",
        );
        // These two are not in the public protocol; WebKit has no other way to
        // ask for them.
        add_method(class, sel!(_focusWebView:), focus as *const (), c"v@:@");
        add_method(
            class,
            sel!(_webView:getWindowFrameWithCompletionHandler:),
            window_frame as *const (),
            c"v@:@@?",
        );
        // WebKit asks a delegate what it implements only when it is set.
        view.setUIDelegate(Some(&delegate));
    }
}

/// Add a method unless `class` already has it.
///
/// # Safety
///
/// `function` must be an `extern "C-unwind"` function whose arguments are what
/// `selector` is called with, and `types` must be its type encoding.
unsafe fn add_method(class: &AnyClass, selector: Sel, function: *const (), types: &CStr) {
    // SAFETY: a function pointer, as the caller promises.
    let implementation = unsafe { std::mem::transmute::<*const (), Imp>(function) };
    let class = std::ptr::from_ref(class).cast_mut();
    // SAFETY: a registered class; the runtime does its own locking.
    let added = unsafe { class_addMethod(class, selector, implementation, types.as_ptr()) };
    if !added.as_bool() {
        tracing::debug!(target: "hook", "[webkit] wry already implements {selector}");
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

/// Show a page's message as a sheet on its window. The page stands still until
/// `answer` is called, with whether OK was pressed.
fn show_dialog(
    view: &WKWebView,
    frame: &WKFrameInfo,
    message: &NSString,
    can_cancel: bool,
    input: Option<&NSTextField>,
    answer: impl FnOnce(bool) + 'static,
) {
    let answer = Answer(Cell::new(Some(answer)));
    let Some(window) = view.window() else {
        return;
    };
    // SAFETY: plain getters of live objects.
    let (host, port) = unsafe {
        let origin = frame.securityOrigin();
        (origin.host(), origin.port())
    };

    let alert = NSAlert::new(view.mtm());
    alert.setMessageText(&NSString::from_str(&dialog_title(&host.to_string(), port)));
    alert.setInformativeText(&NSString::from_str(&shorten(&message.to_string())));
    alert.addButtonWithTitle(ns_string!("OK"));
    if can_cancel {
        alert.addButtonWithTitle(ns_string!("Cancel"));
    }
    let sheet = alert.window();
    // A page must not be able to keep Pouch from quitting.
    sheet.setPreventsApplicationTerminationWhenModal(false);
    if let Some(input) = input {
        alert.setAccessoryView(Some(input));
        sheet.setInitialFirstResponder(Some(input));
    }
    let on_close = RcBlock::new(move |response: NSModalResponse| {
        answer.call(response == NSAlertFirstButtonReturn);
    });
    alert.beginSheetModalForWindow_completionHandler(&window, Some(&on_close));
}

/// Calls its function once: with the button that closed the dialog, or with
/// "Cancel" when the dialog goes away without one. WebKit raises an exception
/// if a page never gets its answer.
struct Answer<F: FnOnce(bool)>(Cell<Option<F>>);

impl<F: FnOnce(bool)> Answer<F> {
    fn call(&self, ok: bool) {
        if let Some(function) = self.0.take() {
            function(ok);
        }
    }
}

impl<F: FnOnce(bool)> Drop for Answer<F> {
    fn drop(&mut self) {
        self.call(false);
    }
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
    use std::rc::Rc;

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

    #[test]
    fn a_page_gets_exactly_one_answer() {
        let answers = Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = |answers: &Rc<std::cell::RefCell<Vec<bool>>>| {
            let answers = answers.clone();
            Answer(Cell::new(Some(move |ok| answers.borrow_mut().push(ok))))
        };

        let pressed = record(&answers);
        pressed.call(true);
        pressed.call(false);
        drop(pressed);
        assert_eq!(*answers.borrow(), [true]);

        drop(record(&answers));
        assert_eq!(*answers.borrow(), [true, false]);
    }
}
