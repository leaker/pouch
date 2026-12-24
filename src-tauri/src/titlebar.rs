//! macOS titlebar accessory: three small SF Symbol buttons on the right of
//! every window's titlebar (main + extras).
//!
//! Visual order (left to right):
//!
//!   1. `folder` — Reveal Pouch folder in Finder. Pairs with
//!      `View → Reveal Pouch Folder in Finder` (Cmd+Shift+O); both call
//!      [`crate::util::reveal_pouch_folder`]. Process-global action — same
//!      behaviour regardless of which window's button you click.
//!   2. `arrow.clockwise` — Reload. Pairs with `View → Reload from Config`
//!      (Cmd+R); both call [`crate::reload_from_config`] which restarts the
//!      whole process via [`tauri::AppHandle::restart`] — see README §2.5.
//!      Process-global action — same behaviour regardless of which window's
//!      button you click.
//!   3. `wrench.and.screwdriver` / `wrench.and.screwdriver.fill` — Toggle
//!      DevTools for **this window**. Pairs with the `View → Open DevTools`
//!      (F12) menubar entry, which targets the focused window. The button's
//!      image swaps between the outlined symbol (DevTools currently closed)
//!      and the filled symbol (DevTools currently open) so the icon doubles
//!      as a state indicator. All three triggers (this button, F12, the
//!      menubar entry) go through [`toggle_devtools`], which keeps the icon
//!      in sync.
//!
//! # Per-window plumbing
//!
//! The DevTools button acts on the window it sits in. To avoid declaring a
//! separate Objective-C class per window we give `ButtonHandler` a single
//! `RefCell<String>` ivar holding the window label, and instantiate one handler
//! per window at install time. The AppHandle is still shared (process-global)
//! so we keep that in a thread local.
//!
//! `DEVTOOLS_BUTTONS` is a `HashMap<String, Retained<NSButton>>` keyed by
//! window label so [`toggle_devtools`] can find the right button.

use std::cell::OnceCell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplicationPresentationOptions, NSAutoresizingMaskOptions, NSButton, NSControlSize, NSImage,
    NSLayoutAttribute, NSProgressIndicator, NSProgressIndicatorStyle,
    NSTitlebarAccessoryViewController, NSToolbar, NSView, NSWindow, NSWindowToolbarStyle,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use tauri::{AppHandle, Manager, WebviewWindow, WindowEvent};

use crate::util::reveal_pouch_folder;

/// SF Symbol name used for the DevTools button when DevTools are **closed**
/// (outlined wrench-and-screwdriver glyph).
const DEVTOOLS_SYMBOL_CLOSED: &str = "wrench.and.screwdriver";
/// SF Symbol name used for the DevTools button when DevTools are **open**
/// (filled wrench-and-screwdriver glyph) — doubles as a state indicator so
/// the user can tell at a glance whether DevTools are currently visible.
const DEVTOOLS_SYMBOL_OPEN: &str = "wrench.and.screwdriver.fill";
/// Accessibility / tooltip label shared between the two DevTools symbol
/// variants. Kept identical because the underlying action (toggle) is the
/// same regardless of state — the visual swap conveys the state delta.
const DEVTOOLS_A11Y_LABEL: &str = "Toggle DevTools";

/// Frame of the accessory view's contentView in points. Apple's HIG-leaning
/// titlebar accessories are usually ~28pt tall (matching toolbar buttons).
/// Each button gets 36pt of width — comfortable hit target for an SF Symbol
/// without crowding the traffic-light controls — and 4pt of horizontal
/// spacing separates adjacent buttons.
const BUTTON_W: f64 = 36.0;
const BUTTON_H: f64 = 28.0;
const BUTTON_SPACING: f64 = 4.0;
const BUTTON_COUNT: f64 = 3.0;
/// Spinning `NSProgressIndicator` size. 16pt is the conventional small-spinner
/// edge length on macOS (`NSControlSize::Small` renders the spinner art at
/// 16x16). Vertically centered inside the 28pt-tall accessory contentView at
/// y = (28 - 16) / 2 = 6.
const SPINNER_SIZE: f64 = 16.0;
const SPINNER_Y: f64 = (BUTTON_H - SPINNER_SIZE) / 2.0;
/// Spinner sits on the **left** of the three buttons so the user perceives
/// the loading state before scanning across to the action buttons. When the
/// spinner is hidden (the default — `setDisplayedWhenStopped(false)`) the
/// 16pt slot just shows blank titlebar background, which is the desired
/// visual outcome — no jiggle-on-show needed.
const ACCESSORY_W: f64 =
    SPINNER_SIZE + BUTTON_SPACING + BUTTON_W * BUTTON_COUNT + BUTTON_SPACING * (BUTTON_COUNT - 1.0);
const ACCESSORY_H: f64 = BUTTON_H;

// =====================================================================
// ButtonHandler — declared NSObject subclass owning the buttons' actions.
// =====================================================================
//
// One instance per window. The single `window_label` ivar lets each window's
// DevTools button toggle DevTools on its own webview without us declaring
// a separate Obj-C class per window.

/// Ivars carried by every `ButtonHandler` instance. Declared as a separate
/// type because `define_class!` in objc2 0.6 takes `#[ivars = TypeName]`
/// and does not accept inline struct fields.
///
/// `label` is wrapped in `RefCell` because objc2's class ivars are only
/// mutable through interior mutability (selectors take `&self`); we set it
/// once in [`ButtonHandler::new`] and only ever borrow it immutably
/// afterwards, but `RefCell` is the cheapest "owns a `String`" wrapper
/// that satisfies the contract (`Cell` would force `Copy`, which `String`
/// isn't).
struct ButtonHandlerIvars {
    label: RefCell<String>,
}

define_class!(
    /// NSObject subclass receiving the `revealFolder:` / `reload:` /
    /// `toggleDevTools:` actions. The DevTools handler reads the
    /// `ButtonHandlerIvars::label` ivar (via `self.ivars()`) to dispatch
    /// into the right webview; reveal / reload are process-global and
    /// ignore the ivar.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "PouchButtonHandler"]
    #[ivars = ButtonHandlerIvars]
    struct ButtonHandler;

    unsafe impl NSObjectProtocol for ButtonHandler {}

    impl ButtonHandler {
        /// `-revealFolder:` — process-global; ignores the window label ivar.
        #[unsafe(method(revealFolder:))]
        fn reveal_folder(&self, _sender: Option<&AnyObject>) {
            if let Err(e) = reveal_pouch_folder() {
                tracing::warn!(
                    target: "hook",
                    "[titlebar] reveal_pouch_folder failed: {e}"
                );
            }
        }

        /// `-reload:` — process-global; ignores the window label ivar.
        /// Restarts the whole application — see [`crate::reload_from_config`]
        /// / README §2.5.
        #[unsafe(method(reload:))]
        fn reload(&self, _sender: Option<&AnyObject>) {
            APP_HANDLE.with(|cell| {
                if let Some(app) = cell.get() {
                    crate::reload_from_config(app);
                } else {
                    tracing::warn!(
                        target: "hook",
                        "[titlebar] reload: AppHandle not initialised; skipping"
                    );
                }
            });
        }

        /// `-toggleDevTools:` — per-window; reads the `label` ivar to
        /// pick the right webview. Mirrors the `View → Open DevTools` (F12)
        /// menubar entry, which targets the focused window.
        #[unsafe(method(toggleDevTools:))]
        fn toggle_devtools(&self, _sender: Option<&AnyObject>) {
            let label = self.ivars().label.borrow().clone();
            APP_HANDLE.with(|cell| {
                let Some(app) = cell.get() else {
                    tracing::warn!(
                        target: "hook",
                        "[titlebar] toggleDevTools: AppHandle not initialised; skipping"
                    );
                    return;
                };
                let Some(window) = app.get_webview_window(&label) else {
                    tracing::warn!(
                        target: "hook",
                        "[titlebar] toggleDevTools: webview {:?} not found",
                        label
                    );
                    return;
                };
                toggle_devtools(&window);
            });
        }
    }
);

impl ButtonHandler {
    fn new(mtm: MainThreadMarker, label: String) -> Retained<Self> {
        let alloc = Self::alloc(mtm).set_ivars(ButtonHandlerIvars {
            label: RefCell::new(label),
        });
        unsafe { msg_send![super(alloc), init] }
    }
}

// Per-window handler instances and per-window DevTools button references.
// Both are `MainThreadOnly` (handler instances) or strictly main-thread
// (button references) so a thread-local is the simplest correct shape.
//
// We keep `Retained<ButtonHandler>` alive for the process lifetime: NSButton's
// `target` is a *weak* reference (per AppKit docs and the objc2-app-kit
// `setTarget:` Safety note), so dropping the `Retained` would dangle the
// next click. The map keyed by label means main-window + per-extra-window
// handlers all live until process exit.
thread_local! {
    /// Per-window `ButtonHandler` instances, keyed by window label. Holds
    /// the strong retain so target-action wiring stays valid.
    static HANDLERS: RefCell<HashMap<String, Retained<ButtonHandler>>> = RefCell::new(HashMap::new());

    /// AppHandle bridge for the reload / devtools actions. Populated by
    /// the first [`install_titlebar_accessory`] call and read by every
    /// `ButtonHandler` selector. Main-thread-local because every reader
    /// (button action) and writer (the install path) all run on the main
    /// thread.
    static APP_HANDLE: OnceCell<AppHandle> = const { OnceCell::new() };

    /// Per-window DevTools `NSButton` references so
    /// [`update_devtools_button_image`] can swap the icon (outlined ↔ filled)
    /// for the right window. Retained because we don't own a +1 from
    /// `add_devtools_button` (NSButton's host NSView retains it on
    /// `addSubview:`); we explicitly retain an extra reference for our own
    /// bookkeeping.
    static DEVTOOLS_BUTTONS: RefCell<HashMap<String, Retained<NSButton>>> = RefCell::new(HashMap::new());

    /// Per-window `NSProgressIndicator` (spinning style) references so
    /// [`set_loading`] can start / stop the spinner from the page-load
    /// listener. Retained for the same reason the `DEVTOOLS_BUTTONS` entries
    /// are: the parent NSView retains the spinner on `addSubview:`, but we
    /// keep a strong reference for explicit lookup-by-label. Cleaned up by
    /// [`cleanup_window_accessory`] on `WindowEvent::Destroyed`.
    static SPINNERS: RefCell<HashMap<String, Retained<NSProgressIndicator>>> = RefCell::new(HashMap::new());
}

/// Install the titlebar accessory on `ns_window_ptr` for the given window
/// label. Idempotent across calls but typically only invoked once per
/// window from `lib.rs::setup` (or the New Window dialog).
///
/// # Safety
///
/// `ns_window_ptr` MUST be a valid `NSWindow *` (autoreleased — we treat
/// it as a borrow). Tauri's `WebviewWindow::ns_window()` is the only
/// caller path we wire up.
unsafe fn install_on_ns_window(
    ns_window_ptr: *mut c_void,
    mtm: MainThreadMarker,
    label: &str,
    loading: bool,
) {
    if ns_window_ptr.is_null() {
        tracing::warn!(target: "hook", "[titlebar] ns_window pointer was null; skipping");
        return;
    }
    // Borrow the autoreleased NSWindow — do NOT take ownership; Tauri's
    // autorelease pool drains it after `setup` returns.
    let window: &NSWindow = unsafe { &*(ns_window_ptr as *mut NSWindow) };
    add_toolbar(window, mtm);

    // One handler instance per window — held in `HANDLERS` for process
    // lifetime so target-action wiring stays valid.
    let handler = HANDLERS.with(|cell| {
        let mut map = cell.borrow_mut();
        map.entry(label.to_string())
            .or_insert_with(|| ButtonHandler::new(mtm, label.to_string()))
            .clone()
    });
    // `Retained<ButtonHandler>` derefs to `ButtonHandler`, which inherits
    // from `NSObject`; cast that pointer to `&AnyObject` for the
    // target-action API.
    let target_obj: &AnyObject =
        unsafe { &*((&*handler) as *const ButtonHandler as *const AnyObject) };

    // Container view sized to ACCESSORY_W × ACCESSORY_H — the three
    // buttons are positioned manually inside it. NSStackView would also
    // work but adds an auto-layout dependency and complicates the frame
    // math we already need anyway, so we keep it explicit.
    let content_frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(ACCESSORY_W, ACCESSORY_H),
    );
    let content: Retained<NSView> = NSView::initWithFrame(NSView::alloc(mtm), content_frame);

    // ---- Loading spinner (leftmost) ----
    add_loading_spinner(&content, mtm, label);
    // Started here because the first page-load event comes late: only once
    // the server has answered.
    set_loading(label, loading);

    // Buttons start to the right of the spinner slot, so even when the
    // spinner is hidden (`setDisplayedWhenStopped(false)`) their layout
    // is fixed — no shift on show / hide.
    let buttons_origin_x = SPINNER_SIZE + BUTTON_SPACING;

    // ---- Button 1: Reveal Folder ----
    add_symbol_button(
        &content,
        target_obj,
        mtm,
        buttons_origin_x,
        ns_string!("folder"),
        ns_string!("Reveal Pouch Folder in Finder"),
        ns_string!("Reveal Pouch Folder in Finder (Cmd+Shift+O)"),
        sel!(revealFolder:),
    );

    // ---- Button 2: Reload ----
    add_symbol_button(
        &content,
        target_obj,
        mtm,
        buttons_origin_x + BUTTON_W + BUTTON_SPACING,
        ns_string!("arrow.clockwise"),
        ns_string!("Reload from Config"),
        ns_string!("Reload from Config (Cmd+R)"),
        sel!(reload:),
    );

    // ---- Button 3: Toggle DevTools ----
    // SF Symbol "wrench.and.screwdriver" (outlined) reads as "tools"
    // instantly to anyone who's used Safari / Xcode; available on macOS 11+
    // which is the same baseline the rest of this file already requires
    // (the existing "folder" symbol is also macOS-11-only). The filled
    // variant ("wrench.and.screwdriver.fill") is swapped in when DevTools
    // are open — see [`update_devtools_button_image`].
    add_devtools_button(
        &content,
        target_obj,
        mtm,
        buttons_origin_x + (BUTTON_W + BUTTON_SPACING) * 2.0,
        label,
    );

    // Accessory view controller. `setView` requires the NSView feature.
    let accessory: Retained<NSTitlebarAccessoryViewController> = unsafe {
        let alloc = NSTitlebarAccessoryViewController::alloc(mtm);
        msg_send![alloc, init]
    };
    // AppKit makes the view as high as the titlebar.
    for view in content.subviews() {
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinYMargin | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );
    }
    accessory.setView(&content);
    accessory.setLayoutAttribute(NSLayoutAttribute::Right);

    // Add to NSWindow. `addTitlebarAccessoryViewController:` isn't in
    // objc2-app-kit's typed API surface for our active feature set
    // (the property getter/setter `titlebarAccessoryViewControllers`
    // is, but the convenience `add` method comes from a category that
    // isn't gated on by default), so we call it via `msg_send!`.
    // Safe: the selector exists on every macOS >= 10.10
    // (NSTitlebarAccessoryViewController landed in 10.10).
    let _: () = unsafe { msg_send![window, addTitlebarAccessoryViewController: &*accessory] };
}

/// Lay out the titlebar like that of a window with a toolbar. In a plain one,
/// macOS 27 draws a long title underneath the buttons. Here the title ends
/// before them, and a subtitle has a line of its own.
fn add_toolbar(window: &NSWindow, mtm: MainThreadMarker) {
    let before = window.frame();
    let page = window.contentRectForFrameRect(before).size;

    let toolbar = NSToolbar::new(mtm);
    // It is empty, so its context menu has nothing to offer. macOS 14 does not
    // know this setting yet.
    if toolbar.respondsToSelector(sel!(setAllowsDisplayModeCustomization:)) {
        toolbar.setAllowsDisplayModeCustomization(false);
    }
    window.setToolbarStyle(NSWindowToolbarStyle::UnifiedCompact);
    window.setToolbar(Some(&toolbar));
    hide_toolbar_in_fullscreen(window);

    // The web view reaches underneath the titlebar. Make the window that much
    // higher, so that the page gets the size meant for it.
    let titlebar = window.frame().size.height - window.contentLayoutRect().size.height;
    let size = NSSize::new(before.size.width, page.height + titlebar);
    let origin = NSPoint::new(before.origin.x, before.max().y - size.height);
    window.setFrame_display(NSRect::new(origin, size), true);
}

/// A window with a toolbar keeps it in fullscreen, unless its delegate says
/// otherwise. tao's delegate takes what AppKit proposes.
fn hide_toolbar_in_fullscreen(window: &NSWindow) {
    extern "C-unwind" fn options(
        _: &AnyObject,
        _: Sel,
        _: Option<&NSWindow>,
        proposed: NSApplicationPresentationOptions,
    ) -> NSApplicationPresentationOptions {
        proposed | NSApplicationPresentationOptions::AutoHideToolbar
    }

    let Some(delegate) = window.delegate() else {
        return;
    };
    let delegate: &AnyObject = (*delegate).as_ref();
    let method = delegate
        .class()
        .instance_method(sel!(window:willUseFullScreenPresentationOptions:));
    if let Some(method) = method {
        // SAFETY: the function has the signature of the protocol's method.
        unsafe {
            method.set_implementation(std::mem::transmute::<*const (), Imp>(options as *const ()))
        };
    }
}

/// Helper: build one image-only NSButton wired to `target`/`action`, place
/// it at `(x_origin, 0)` inside `content`, and register `tooltip` on hover.
/// Returns nothing; on failure to resolve the SF Symbol the button is
/// simply skipped and a warning is logged (matches the previous single-
/// button behaviour — failures are non-fatal because the menubar still
/// has paired entries for every button).
///
/// The 8 args are all independently meaningful (NSView host, ObjC target,
/// MainThreadMarker, layout x, three distinct strings, and the action
/// selector); bundling them into an ad-hoc struct would obscure the
/// per-call differences at the call sites without paying for itself.
#[allow(clippy::too_many_arguments)]
fn add_symbol_button(
    content: &NSView,
    target: &AnyObject,
    mtm: MainThreadMarker,
    x_origin: f64,
    symbol_name: &NSString,
    a11y_label: &NSString,
    tooltip: &NSString,
    action: Sel,
) {
    // SF Symbols are a system asset on macOS 11+.
    let Some(image) =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(symbol_name, Some(a11y_label))
    else {
        tracing::warn!(
            target: "hook",
            "[titlebar] SF Symbol unavailable (macOS < 11?); skipping button"
        );
        return;
    };

    let button =
        unsafe { NSButton::buttonWithImage_target_action(&image, Some(target), Some(action), mtm) };
    button.setFrame(NSRect::new(
        NSPoint::new(x_origin, 0.0),
        NSSize::new(BUTTON_W, BUTTON_H),
    ));
    button.setBordered(false);
    // toolTip is on NSView (button.setToolTip is the inherited setter).
    // Hover delay is the system default (~half a second).
    button.setToolTip(Some(tooltip));
    content.addSubview(&button);
}

/// Build the DevTools toggle button (initial outlined symbol — DevTools start
/// closed) and stash a `Retained` clone of it in `DEVTOOLS_BUTTONS` keyed by
/// `label` so [`update_devtools_button_image`] can later swap its image.
/// Wires the `toggleDevTools:` selector. Failures (SF Symbol unavailable on
/// macOS < 11) are non-fatal — the menubar entry / F12 still toggle DevTools.
fn add_devtools_button(
    content: &NSView,
    target: &AnyObject,
    mtm: MainThreadMarker,
    x_origin: f64,
    label: &str,
) {
    let symbol_name = NSString::from_str(DEVTOOLS_SYMBOL_CLOSED);
    let a11y_label = NSString::from_str(DEVTOOLS_A11Y_LABEL);
    let Some(image) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &symbol_name,
        Some(&a11y_label),
    ) else {
        tracing::warn!(
            target: "hook",
            "[titlebar] DevTools SF Symbol unavailable (macOS < 11?); skipping button"
        );
        return;
    };

    let button = unsafe {
        NSButton::buttonWithImage_target_action(
            &image,
            Some(target),
            Some(sel!(toggleDevTools:)),
            mtm,
        )
    };
    button.setFrame(NSRect::new(
        NSPoint::new(x_origin, 0.0),
        NSSize::new(BUTTON_W, BUTTON_H),
    ));
    button.setBordered(false);
    button.setToolTip(Some(ns_string!("Toggle DevTools (F12)")));
    content.addSubview(&button);

    DEVTOOLS_BUTTONS.with(|cell| {
        cell.borrow_mut().insert(label.to_string(), button);
    });
}

/// Build a small spinning `NSProgressIndicator` and stash a `Retained` clone
/// in `SPINNERS` keyed by `label` so [`set_loading`] can start / stop it from
/// the page-load listener. The indicator is configured to **auto-hide while
/// stopped** (`setDisplayedWhenStopped(false)`) so we never have to manage
/// `setHidden:` ourselves — `startAnimation:` makes it visible, `stopAnimation:`
/// makes it disappear. Threaded animation keeps the spinner smooth even when
/// the main run loop is busy with WKWebView navigation work.
fn add_loading_spinner(content: &NSView, mtm: MainThreadMarker, label: &str) {
    let spinner: Retained<NSProgressIndicator> = NSProgressIndicator::initWithFrame(
        NSProgressIndicator::alloc(mtm),
        NSRect::new(
            NSPoint::new(0.0, SPINNER_Y),
            NSSize::new(SPINNER_SIZE, SPINNER_SIZE),
        ),
    );
    spinner.setStyle(NSProgressIndicatorStyle::Spinning);
    spinner.setControlSize(NSControlSize::Small);
    // Spinning style is inherently indeterminate, but AppKit defaults to
    // determinate (range 0..100); flipping this explicit avoids a subtle
    // first-frame glitch on some macOS versions.
    spinner.setIndeterminate(true);
    // SAFETY: `setUsesThreadedAnimation:` is marked `unsafe` in objc2-app-kit
    // because it spawns a secondary animation thread; safe in practice for
    // the spinning style which is the documented use case.
    unsafe {
        spinner.setUsesThreadedAnimation(true);
    }
    spinner.setDisplayedWhenStopped(false);
    content.addSubview(&spinner);

    SPINNERS.with(|cell| {
        cell.borrow_mut().insert(label.to_string(), spinner);
    });
}

/// Start (`loading = true`) or stop (`loading = false`) the spinning loading
/// indicator for `label`. Called from the cross-platform page-load listener
/// in `lib.rs`. Silent no-op when no spinner is registered for `label` (e.g.
/// the install path was skipped because we're on a non-macOS build, or the
/// listener fired after `cleanup_window_accessory` ran on `Destroyed`).
pub fn set_loading(label: &str, loading: bool) {
    SPINNERS.with(|cell| {
        let map = cell.borrow();
        let Some(spinner) = map.get(label) else {
            return;
        };
        // SAFETY: `startAnimation:` / `stopAnimation:` are marked `unsafe`
        // in objc2-app-kit because they take an `AnyObject` sender that the
        // method dispatch could (in theory) treat unsoundly; passing `None`
        // is the canonical "no sender" form documented by AppKit and is
        // always safe.
        unsafe {
            if loading {
                spinner.startAnimation(None);
            } else {
                spinner.stopAnimation(None);
            }
        }
    });
}

/// Open or close `window`'s inspector: for its titlebar button, F12 and the
/// menu.
pub fn toggle_devtools(window: &WebviewWindow) {
    let open = !window.is_devtools_open();
    if open {
        window.open_devtools();
    } else {
        window.close_devtools();
    }
    update_devtools_button_image(window.label(), open);
}

/// Swap the DevTools button's image for `label` to reflect `is_open`, so that
/// the icon follows the inspector whichever way it was toggled. Silent no-op
/// when the button hasn't been installed (e.g. SF Symbol unavailable at boot,
/// or `label` doesn't match any installed window) or when the requested symbol
/// can't be resolved.
fn update_devtools_button_image(label: &str, is_open: bool) {
    let symbol_name = if is_open {
        DEVTOOLS_SYMBOL_OPEN
    } else {
        DEVTOOLS_SYMBOL_CLOSED
    };
    let symbol_ns = NSString::from_str(symbol_name);
    let a11y_ns = NSString::from_str(DEVTOOLS_A11Y_LABEL);
    let Some(image) =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&symbol_ns, Some(&a11y_ns))
    else {
        tracing::warn!(
            target: "hook",
            "[titlebar] update_devtools_button_image: SF Symbol {:?} unavailable",
            symbol_name
        );
        return;
    };
    DEVTOOLS_BUTTONS.with(|cell| {
        if let Some(button) = cell.borrow().get(label) {
            button.setImage(Some(&image));
        }
    });
}

/// Drop the per-window `ButtonHandler` and `NSButton` retains we keep in the
/// thread-local maps for `label`. Called from `lib.rs`'s
/// `WindowEvent::Destroyed` listener so closing a window (Cmd+W / red traffic
/// light / `WebviewWindow::close`) actually releases our extra retains and
/// lets Cocoa's autorelease pool reclaim the accessory chain on the same run
/// loop tick — leaving the `Retained<NSButton>` in the map appears to delay /
/// stall the AppKit close path on multi-window builds, which surfaces as a
/// hang on Cmd+W.
///
/// Safe to call from any thread (the underlying `thread_local!`s are only
/// ever populated and read on the AppKit main thread, and this function is
/// expected to run on the main thread because Tauri's `on_window_event`
/// dispatches to the main thread on macOS — see Tauri v2 source). A miss
/// (label not in map) is a silent no-op so re-firing on a label that was
/// never installed (SF Symbol unavailable on macOS < 11) doesn't panic.
pub fn cleanup_window_accessory(label: &str) {
    tracing::debug!(target: "hook", "[titlebar] cleanup start label={}", label);
    HANDLERS.with(|cell| {
        cell.borrow_mut().remove(label);
    });
    DEVTOOLS_BUTTONS.with(|cell| {
        cell.borrow_mut().remove(label);
    });
    SPINNERS.with(|cell| {
        cell.borrow_mut().remove(label);
    });
    tracing::debug!(target: "hook", "[titlebar] cleanup done label={}", label);
}

/// Add the buttons and the spinner to a new window; the spinner turns if the
/// window is `loading` a page already.
/// Resolves the NSWindow handle from the Tauri webview window, stashes the
/// AppHandle for the reload / devtools button actions on first call, and
/// forwards to [`install_on_ns_window`] with the window's label so the
/// per-window DevTools toggle picks the right webview.
pub fn install_titlebar_accessory(window: &WebviewWindow, loading: bool) -> tauri::Result<()> {
    tracing::debug!(
        target: "hook",
        "[titlebar] install start label={}",
        window.label()
    );
    let mtm = MainThreadMarker::new()
        .expect("install_titlebar_accessory must be called on the main thread");

    // Stash the AppHandle for the reload / devtools button actions on first
    // call. `set` returns Err if already initialised, which is expected on
    // every install after the first; we just ignore it because subsequent
    // installs are guaranteed to be passed the same AppHandle.
    APP_HANDLE.with(|cell| {
        let _ = cell.set(window.app_handle().clone());
    });

    let label = window.label().to_string();
    let ns_window = window.ns_window()?;
    // SAFETY: Tauri's contract on `ns_window()` returns a valid autoreleased
    // NSWindow pointer; we borrow it without taking ownership.
    unsafe { install_on_ns_window(ns_window, mtm, &label, loading) };

    // Wire `WindowEvent::Destroyed` to drop the per-window retains we just
    // stashed in the thread-local maps. Without this, closing a non-final
    // window via Cmd+W (PredefinedMenuItem::close_window → -[NSWindow
    // performClose:]) leaves `Retained<ButtonHandler>` and
    // `Retained<NSButton>` pinning the accessory chain, which appears to
    // stall the AppKit close path on multi-window builds — observable as a
    // hang where the window decorations don't disappear and subsequent
    // input is dropped. Registering inside `install_titlebar_accessory`
    // means every accessory-bearing window (main + startup `windows[]` +
    // Cmd+N) gets the cleanup automatically — no extra call site needed.
    let cleanup_label = label.clone();
    window.on_window_event(move |event| {
        // Trace EVERY window event (CloseRequested, Focused, Destroyed, ...).
        // The wry `WindowEvent` Debug impl is sufficient for distinguishing
        // close-path stages (`CloseRequested` → `Destroyed`) when diagnosing
        // hangs reported during Cmd+W; keep at trace level so a normal `info`
        // run isn't deafened by Focused / Resized chatter.
        tracing::trace!(
            target: "hook",
            "[window:{cleanup_label}] event={:?}",
            event
        );
        if matches!(event, WindowEvent::Destroyed) {
            tracing::debug!(
                target: "hook",
                "[window:{cleanup_label}] Destroyed -> cleanup_window_accessory"
            );
            cleanup_window_accessory(&cleanup_label);
        }
    });

    tracing::debug!(target: "hook", "[titlebar] install done label={}", label);
    Ok(())
}
