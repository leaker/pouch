//! What wry leaves out of its macOS web view.
//!
//! [`complete`] fills the gaps in wry's own Objective-C classes at run time,
//! so every window gets them:
//!
//! - **The proxy's certificate.** Only the navigation delegate can have WebKit
//!   accept it. See [`crate::challenge`].
//! - **Pages that do not load.** wry's navigation delegate hears only of those
//!   that do, so the window would wait for the others for ever.
//! - **The inspector's button.** It shows whether the inspector is open.
//! - **Page dialogs.** wry's UI delegate has none, so `alert()` shows nothing,
//!   `confirm()` is always false and `prompt()` always null.
//! - **`window.close()` and `window.focus()`.** The same delegate ignores them.
//!   A link that reuses a window, with `target="name"`, needs the second one,
//!   or the page changes somewhere behind the window it was clicked in.
//! - **Leaving a page and printing it.** Without the delegate, a page never gets
//!   to ask whether to throw away what the user has entered, and
//!   `window.print()` does nothing.
//! - **`screenX` and `outerWidth`.** Without an answer from the delegate they
//!   are 0, and a page that centres a login window over itself puts it in a
//!   corner of the screen.
//! - **Drag and drop.** Every window is built with
//!   `disable_drag_drop_handler()`, so pages receive the HTML5 drag events.
//!   wry's `WKWebView` subclass still overrides `draggingUpdated:` and answers
//!   "copy" where WebKit answered "not here". AppKit then delivers the drop
//!   anyway and WebKit loads the dropped file or link in place of the page.
//! - **Links to other apps.** See [`crate::external`].
//! - **Finding.** The find bar takes a web view for a text that can be edited.
//! - **Downloads.** See [`crate::downloads`].
//! - **The name of the browser.** See [`user_agent`].
//! - **Scripts.** Pages get those from `inject/` as they are when a page is
//!   loaded again, and none of those that Tauri and wry have for their own apps.
//!
//! All of it still applies to wry's dev branch as of December 2026. Windows
//! needs none of this: WebView2 has its own dialogs, closes windows, and opens
//! an unhandled drop in a new tab.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{mpsc, OnceLock};

use block2::Block;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{class, msg_send, sel, MainThreadOnly};
use objc2_app_kit::NSTextField;
use objc2_foundation::{ns_string, NSBundle, NSError, NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{
    WKFrameInfo, WKNavigationAction, WKNavigationActionPolicy, WKNavigationType,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
};
use tauri::{AppHandle, Manager, WebviewWindow};
use url::Url;

use crate::{alert, browse, challenge, downloads, external, failed_page, objc, titlebar, window};

/// Set with the first window.
static APP: OnceLock<AppHandle> = OnceLock::new();

/// wry's own [`decide`] and [`create_window`].
static WRY_DECIDES: OnceLock<Imp> = OnceLock::new();
static WRY_CREATES: OnceLock<Imp> = OnceLock::new();

/// What Safari on this Mac calls itself. A web view leaves out the last part,
/// with the version, and some sites then ask for a newer browser. (WebView2
/// calls itself Edge.)
pub(crate) fn user_agent() -> Option<String> {
    let safari = NSBundle::bundleWithPath(ns_string!("/Applications/Safari.app"))?;
    let version = safari.objectForInfoDictionaryKey(ns_string!("CFBundleShortVersionString"))?;
    let version = version.downcast::<NSString>().ok()?;
    // Safari names this macOS and this WebKit on every Mac.
    Some(format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
         (KHTML, like Gecko) Version/{version} Safari/605.1.15"
    ))
}

/// Fill the gaps. Call it for every new window: the first call changes the
/// classes, which later windows share.
pub(crate) fn complete(window: &WebviewWindow) -> tauri::Result<()> {
    let app = window.app_handle().clone();
    window.with_webview(move |webview| {
        APP.get_or_init(|| {
            // SAFETY: `inner()` is this window's live WKWebView, and Tauri
            // runs the closure on the main thread.
            let view = unsafe { &*webview.inner().cast::<WKWebView>() };
            downloads::take_over(&app, view);
            complete_navigation_delegate(view);
            complete_ui_delegate(view);
            hide_replace(view);
            use_webkit_drag_handling(view);
            app
        });
    })
}

/// Give wry's navigation delegate what it lacks. Without the first of these the
/// proxy could not answer for any https site. Comes after everything else that
/// adds methods to the delegate.
fn complete_navigation_delegate(view: &WKWebView) {
    // SAFETY: read and set back on the main thread. Each function takes what
    // WebKit passes to its selector, and the type strings say the same.
    unsafe {
        let Some(delegate) = view.navigationDelegate() else {
            return;
        };
        let object: &AnyObject = (*delegate).as_ref();
        let class = object.class();
        objc::set_method(
            class,
            sel!(webView:didReceiveAuthenticationChallenge:completionHandler:),
            challenge::from_page as *const (),
            c"v@:@@@?",
        );
        let wry_decides = objc::set_method(
            class,
            sel!(webView:decidePolicyForNavigationAction:decisionHandler:),
            decide as *const (),
            c"v@:@@@?",
        );
        if let Some(wry_decides) = wry_decides {
            WRY_DECIDES.get_or_init(|| wry_decides);
        }
        objc::add_method(
            class,
            sel!(webView:didStartProvisionalNavigation:),
            did_start as *const (),
            c"v@:@@",
        );
        objc::add_method(
            class,
            sel!(webView:didFailProvisionalNavigation:withError:),
            did_fail_to_start as *const (),
            c"v@:@@@",
        );
        objc::add_method(
            class,
            sel!(webView:didFailNavigation:withError:),
            did_break_off as *const (),
            c"v@:@@@",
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
        let wry_creates = objc::set_method(
            class,
            sel!(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:),
            create_window as *const (),
            c"@@:@@@@",
        );
        if let Some(wry_creates) = wry_creates {
            WRY_CREATES.get_or_init(|| wry_creates);
        }
        // The methods with an underscore are not in the public protocol; WebKit
        // has no other way to ask for them.
        objc::add_method(
            class,
            sel!(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:),
            run_before_unload as *const (),
            c"v@:@@@@?",
        );
        objc::add_method(
            class,
            sel!(_webView:printFrame:pdfFirstPageSize:completionHandler:),
            print_frame as *const (),
            c"v@:@@{CGSize=dd}@?",
        );
        objc::add_method(
            class,
            sel!(webViewDidClose:),
            did_close as *const (),
            c"v@:@",
        );
        objc::add_method(class, sel!(_focusWebView:), focus as *const (), c"v@:@");
        objc::add_method(
            class,
            sel!(_webView:getWindowFrameWithCompletionHandler:),
            window_frame as *const (),
            c"v@:@@?",
        );
        // The inspector opens and closes in ways that Pouch has no part in, such
        // as "Inspect Element" and its own close button.
        objc::add_method(
            class,
            sel!(_webView:didAttachLocalInspector:),
            inspector_opened as *const (),
            c"v@:@@",
        );
        objc::add_method(
            class,
            sel!(_webView:willCloseLocalInspector:),
            inspector_closes as *const (),
            c"v@:@@",
        );
        // WebKit asks a delegate what it implements only when it is set.
        view.setUIDelegate(Some(&delegate));
    }
}

/// A page wants to go somewhere, or the user wants it to.
extern "C-unwind" fn decide(
    this: &AnyObject,
    selector: Sel,
    view: &WKWebView,
    action: &WKNavigationAction,
    reply: &Block<dyn Fn(WKNavigationActionPolicy)>,
) {
    if offer_to_app(view, action) {
        return reply.call((WKNavigationActionPolicy::Cancel,));
    }
    // SAFETY: plain getters of live objects.
    let is_reload = unsafe {
        action.navigationType() == WKNavigationType::Reload
            && action
                .targetFrame()
                .is_some_and(|frame| frame.isMainFrame())
    };
    if let Some(app) = APP.get().filter(|_| is_reload) {
        window::refresh_scripts(app);
    }

    type Decide = unsafe extern "C-unwind" fn(
        &AnyObject,
        Sel,
        &WKWebView,
        &WKNavigationAction,
        &Block<dyn Fn(WKNavigationActionPolicy)>,
    );
    match WRY_DECIDES.get() {
        // SAFETY: it was there for this selector, so it takes the same.
        Some(wry) => unsafe {
            std::mem::transmute::<Imp, Decide>(*wry)(this, selector, view, action, reply);
        },
        None => reply.call((WKNavigationActionPolicy::Allow,)),
    }
}

/// A page wants a new window, which wry then asks [`crate::window`] for.
extern "C-unwind" fn create_window(
    this: &AnyObject,
    selector: Sel,
    view: &WKWebView,
    configuration: &AnyObject,
    action: &WKNavigationAction,
    features: &AnyObject,
) -> *mut AnyObject {
    type Create = unsafe extern "C-unwind" fn(
        &AnyObject,
        Sel,
        &WKWebView,
        &AnyObject,
        &WKNavigationAction,
        &AnyObject,
    ) -> *mut AnyObject;
    match WRY_CREATES.get() {
        // An app needs no window of Pouch's.
        Some(wry) if !offer_to_app(view, action) => unsafe {
            // SAFETY: it was there for this selector, so it takes the same.
            let wry = std::mem::transmute::<Imp, Create>(*wry);
            wry(this, selector, view, configuration, action, features)
        },
        _ => std::ptr::null_mut(),
    }
}

/// If the page goes to a link for another app, see to it and return true.
fn offer_to_app(view: &WKWebView, action: &WKNavigationAction) -> bool {
    // SAFETY: plain getters of a live object. The first one is not public, and
    // the second one is nil when no page is behind the action.
    let (clicked, frame, url): (bool, Option<Retained<WKFrameInfo>>, _) = unsafe {
        let clicked = msg_send![action, _isUserInitiated];
        (
            clicked,
            msg_send![action, sourceFrame],
            action.request().URL(),
        )
    };
    let url = url.and_then(|url| url.absoluteString());
    let url = url.and_then(|url| Url::parse(&url.to_string()).ok());
    let Some(url) = url.filter(external::is_for_an_app) else {
        return false;
    };
    // Not the address of the page: a frame of another site may be behind it.
    let site = frame.map_or(site_name("", 0), |frame| site(&frame));
    external::offer(view, &site, &url, clicked);
    true
}

/// From the next page on, run `sources` in every document of `window`, and
/// nothing else. That takes away what Tauri and wry have put there for apps with
/// a front-end of their own: in web sites it breaks `window.print()` and leaves
/// names behind that a page can see. A popup shares its scripts with the window
/// it was opened from.
pub(crate) fn set_scripts(window: &WebviewWindow, sources: Vec<String>) {
    let result = window.with_webview(move |webview| {
        // SAFETY: `controller()` is this window's live WKUserContentController,
        // and Tauri runs the closure on the main thread.
        let controller = unsafe { &*webview.controller().cast::<WKUserContentController>() };
        // SAFETY: plain calls of a live object on the main thread.
        unsafe { controller.removeAllUserScripts() };
        for source in sources {
            let script = WKUserScript::alloc(controller.mtm());
            // SAFETY: as above.
            unsafe {
                let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    script,
                    &NSString::from_str(&source),
                    WKUserScriptInjectionTime::AtDocumentStart,
                    false,
                );
                controller.addUserScript(&script);
            }
        }
    });
    if let Err(e) = result {
        tracing::warn!(target: "hook", "[window] {}: no scripts: {e}", window.label());
    }
}

/// A page is on its way. The one before it stays until the site answers.
extern "C-unwind" fn did_start(_: &AnyObject, _: Sel, view: &WKWebView, _: Option<&AnyObject>) {
    show_progress(view);
}

/// Nothing came of a page.
extern "C-unwind" fn did_fail_to_start(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    _: Option<&AnyObject>,
    error: &NSError,
) {
    show_progress(view);
    failed_page::show(view, error);
}

/// The rest of a page does not come.
extern "C-unwind" fn did_break_off(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    _: Option<&AnyObject>,
    _: &NSError,
) {
    show_progress(view);
}

fn show_progress(view: &WKWebView) {
    // SAFETY: a plain getter.
    let loading = unsafe { view.isLoading() };
    // Every popup starts out empty; that is no page the user is waiting for.
    if loading && matches!(&*address(view), "" | "about:blank") {
        return;
    }
    if let Some(window) = APP.get().and_then(|app| window::of(app, view)) {
        window::show_loading(&window, loading);
    }
}

/// What `view` shows or is about to show; empty if there is no such thing.
pub(crate) fn address(view: &WKWebView) -> String {
    // SAFETY: a plain getter.
    let url = unsafe { view.URL() };
    let url = url.and_then(|url| url.absoluteString());
    url.map(|url| url.to_string()).unwrap_or_default()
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

/// The page has something that the user would lose with it. WebKit asks only if
/// the user has touched the page.
extern "C-unwind" fn run_before_unload(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    _: &NSString,
    _: &WKFrameInfo,
    done: &Block<dyn Fn(Bool)>,
) {
    let done = done.copy();
    let answer = move |leave| done.call((Bool::new(leave),));
    let Some(window) = view.window() else {
        return answer(true);
    };
    let alert = alert::new(
        view.mtm(),
        "Do you want to leave this page?",
        "What you have entered may not be saved.",
        &["Leave Page", "Stay on Page"],
    );
    alert::show_on(&alert, &window, answer);
}

/// The page called `window.print()`.
extern "C-unwind" fn print_frame(
    _: &AnyObject,
    _: Sel,
    view: &WKWebView,
    frame: &AnyObject,
    _: NSSize,
    done: &Block<dyn Fn()>,
) {
    browse::print(view, Some(frame));
    done.call(());
}

thread_local! {
    /// Windows whose page has agreed to be closed.
    static CLOSING: RefCell<HashSet<String>> = RefCell::default();
}

/// Whether `window` can close at once. If not, its page is asked first, and
/// then [`did_close`] closes the window.
pub(crate) fn may_close(window: &WebviewWindow) -> bool {
    if CLOSING.with_borrow_mut(|windows| windows.remove(window.label())) {
        return true;
    }
    let (reply, answer) = mpsc::channel();
    let asked = window.with_webview(move |webview| {
        // SAFETY: `inner()` is this window's live WKWebView, and Tauri runs the
        // closure on the main thread. The method exists since macOS 11, but is
        // not public.
        let at_once: bool = unsafe { msg_send![webview.inner().cast::<WKWebView>(), _tryClose] };
        let _ = reply.send(at_once);
    });
    // On the main thread, the closure has already run.
    asked.is_err() || answer.try_recv().unwrap_or(true)
}

/// The page called `window.close()`, or has nothing against its window being
/// closed. WebKit asks only for windows a page may close: those a script opened,
/// and those with nothing to go back to.
extern "C-unwind" fn did_close(_: &AnyObject, _: Sel, view: &WKWebView) {
    let window = APP.get().and_then(|app| window::of(app, view));
    let Some((window, ns_window)) = window.zip(view.window()) else {
        return;
    };
    CLOSING.with_borrow_mut(|windows| windows.insert(window.label().to_owned()));
    ns_window.performClose(None);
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

extern "C-unwind" fn inspector_opened(_: &AnyObject, _: Sel, view: &WKWebView, _: &AnyObject) {
    show_inspector_state(view, true);
}

extern "C-unwind" fn inspector_closes(_: &AnyObject, _: Sel, view: &WKWebView, _: &AnyObject) {
    show_inspector_state(view, false);
}

fn show_inspector_state(view: &WKWebView, is_open: bool) {
    if let Some(window) = APP.get().and_then(|app| window::of(app, view)) {
        titlebar::show_devtools_state(window.label(), is_open);
    }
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
    // Who is talking, so that a page cannot pass its message off as Pouch's.
    let title = format!("{} says", site(frame));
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

/// The site that `frame` shows, as a name for messages.
fn site(frame: &WKFrameInfo) -> String {
    // SAFETY: plain getters of live objects.
    let (host, port) = unsafe {
        let origin = frame.securityOrigin();
        (origin.host(), origin.port())
    };
    site_name(&host.to_string(), port)
}

/// `port` is 0 for the scheme's default port.
fn site_name(host: &str, port: isize) -> String {
    match (host, port) {
        ("", _) => "This page".to_owned(),
        (host, 0) => host.to_owned(),
        (host, port) => format!("{host}:{port}"),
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

/// Without this, the find bar offers to replace what it finds in the page.
fn hide_replace(view: &WKWebView) {
    extern "C-unwind" fn is_editable(_: &AnyObject, _: Sel) -> Bool {
        Bool::NO
    }
    // SAFETY: every object has this method. Unlike the runtime, it names wry's
    // class and not the one that KVO has put in front of it.
    let class: &AnyClass = unsafe { msg_send![view, class] };
    let function = is_editable as *const ();
    // SAFETY: a method of the protocol `NSTextFinderClient`, with its signature.
    unsafe { objc::add_method(class, sel!(isEditable), function, c"B@:") };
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
    fn a_message_names_its_site() {
        assert_eq!(site_name("example.com", 0), "example.com");
        assert_eq!(site_name("localhost", 3000), "localhost:3000");
        assert_eq!(site_name("", 0), "This page");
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
