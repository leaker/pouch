//! Pouch's own dialogs.
//!
//! - [`tell`] and [`ask`] are plain message boxes, on both platforms.
//! - The "New Window" prompt (macOS) is a native `NSAlert` carrying an
//!   `NSComboBox` that asks for an http(s) URL and, on OK, opens it as an
//!   additional `WebviewWindow`. Its dropdown lists the recently submitted
//!   URLs (persisted by [`crate::storage`]).

#[cfg(target_os = "macos")]
use rfd::MessageLevel;
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
#[cfg(target_os = "macos")]
use tauri::AppHandle;

/// Show a message with an "OK" button and wait until it is closed.
#[cfg(target_os = "macos")]
pub(crate) async fn tell(level: MessageLevel, title: &str, message: &str) {
    AsyncMessageDialog::new()
        .set_level(level)
        .set_title(title)
        .set_description(message)
        .show()
        .await;
}

/// Ask something with two buttons; true when the first one was pressed.
pub(crate) async fn ask(title: &str, message: &str, yes: &str, no: &str) -> bool {
    let answer = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(message)
        .set_buttons(MessageButtons::OkCancelCustom(yes.into(), no.into()))
        .show()
        .await;
    answer == MessageDialogResult::Custom(yes.into())
}

#[cfg(target_os = "macos")]
use objc2::{msg_send, rc::Retained, runtime::AnyObject, MainThreadOnly};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSAlert, NSComboBox, NSImage};
#[cfg(target_os = "macos")]
use objc2_foundation::{ns_string, MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

/// `NSAlertFirstButtonReturn` — AppKit return code for "OK" (the first
/// button we add). Explicit constant because objc2-app-kit doesn't re-export
/// the named constant for our active feature set; `1000` is documented in
/// `<AppKit/NSAlert.h>` and stable since macOS 10.9. Typed as the platform
/// `NSInteger` (which `NSModalResponse` is just a type alias for) so the
/// equality compare against `runModal()`'s return value type-checks without
/// a cast.
#[cfg(target_os = "macos")]
const NS_ALERT_FIRST_BUTTON_RETURN: isize = 1000;

/// Frame width / height of the accessory `NSComboBox`. 500pt is wide enough
/// to show realistic URLs (deep paths, query strings, OAuth callbacks)
/// without horizontal scrolling; 28pt is the default `NSComboBox` height
/// (a touch taller than `NSTextField`'s 24pt because the dropdown chevron
/// adds vertical padding) so the alert layout looks native.
#[cfg(target_os = "macos")]
const ACCESSORY_FIELD_W: f64 = 1280.0;
#[cfg(target_os = "macos")]
const ACCESSORY_FIELD_H: f64 = 28.0;

/// How many history rows the `NSComboBox` dropdown reveals before scrolling.
/// `NSComboBox`'s default is 5; we lift it to 8 so users with a small but
/// growing history rarely have to scroll, while staying short enough that
/// the dropdown doesn't dominate the alert vertically.
#[cfg(target_os = "macos")]
const COMBOBOX_VISIBLE_ITEMS: isize = 8;

/// SF Symbol used as the alert icon. Replaces the default app-bundle icon
/// (the blue Pouch.app folder badge) which is loud and off-topic for a
/// "type a URL" prompt — `globe` reads as a generic, neutral "go to a web
/// address" affordance and matches the http(s)-only contract spelled out
/// in the informative text. Available on macOS 11+ (SF Symbols 1).
#[cfg(target_os = "macos")]
const ALERT_ICON_SYMBOL: &str = "globe";

/// Prompt the user for a URL and, on OK with a valid http(s) URL, open it
/// as an additional `WebviewWindow`. Bound to `File → New Window` (Cmd+N).
///
/// Failure modes (each is non-fatal; the dialog simply closes / no window
/// opens):
/// - User clicks Cancel or hits Escape → silent return.
/// - Submitted text is empty / not http(s) → warn log, no window.
/// - The window cannot be created → warn log, no window.
#[cfg(target_os = "macos")]
pub fn show_new_window_dialog(app: &AppHandle) {
    let raw = match prompt_url_for_new_window() {
        Some(s) => s,
        None => return, // user cancelled
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }

    let url: url::Url = match trimmed.parse() {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(
                target: "hook",
                "[new-window] URL parse failed for {:?}: {}",
                trimmed, e
            );
            return;
        }
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        tracing::warn!(
            target: "hook",
            "[new-window] URL is not http(s); ignoring: {}",
            url
        );
        return;
    }

    match crate::window::open(app, url) {
        // Recorded as typed rather than as parsed, so that the dropdown shows
        // what the user knows (without a trailing slash they never wrote).
        Ok(_) => crate::storage::add_recent_url(trimmed),
        Err(e) => tracing::warn!(target: "hook", "[new-window] no window: {e}"),
    }
}

/// Cmd+N "New Window" entry point — runs the modal `NSAlert` titled "New
/// Window" and returns the user-typed (or selected-from-history) URL. See
/// [`prompt_url_via_alert`] for the shared dialog implementation and
/// failure-mode contract.
#[cfg(target_os = "macos")]
fn prompt_url_for_new_window() -> Option<String> {
    prompt_url_via_alert("New Window", "Enter a URL (http or https):")
}

/// First-launch entry point — used by `lib.rs::run` when the resolved
/// `startup_urls` list is empty (config file missing / field omitted / every
/// entry was non-http(s)). Wraps the same shared `NSAlert` implementation
/// with a "Welcome to Pouch" framing so the user understands this is the
/// initial bootstrap rather than a regular New-Window prompt. On Cancel /
/// Escape `lib.rs::run` calls `std::process::exit(0)` rather than spawning
/// any window — see the matching arm in `lib.rs`.
#[cfg(target_os = "macos")]
pub fn prompt_initial_url() -> Option<String> {
    prompt_url_via_alert("Welcome to Pouch", "Enter a URL to open:")
}

/// Run the modal `NSAlert` and return the contents of its accessory
/// `NSComboBox` on OK, or `None` on Cancel / non-main-thread / a failed
/// `MainThreadMarker::new` (the menu handler always runs on the main thread,
/// so the latter never fires in practice).
///
/// `title` becomes the alert's `messageText` (bold heading) and `info`
/// becomes its `informativeText` (smaller body). Parameterising both lets a
/// single AppKit implementation back both the regular Cmd+N "New Window"
/// prompt and the first-launch "Welcome to Pouch" prompt without duplicating
/// the `NSComboBox` / icon / button wiring below.
#[cfg(target_os = "macos")]
fn prompt_url_via_alert(title: &str, info: &str) -> Option<String> {
    let mtm = MainThreadMarker::new()?;
    let title_ns = NSString::from_str(title);
    let info_ns = NSString::from_str(info);
    unsafe {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&title_ns);
        alert.setInformativeText(&info_ns);

        // Replace the default app-bundle icon (loud blue Pouch folder
        // badge) with a neutral SF Symbol that reads as "go to a web
        // address". Falls through to the AppKit default icon if the symbol
        // isn't available (macOS < 11 — SF Symbols shipped in macOS 11).
        let symbol = NSString::from_str(ALERT_ICON_SYMBOL);
        let a11y = ns_string!("URL");
        if let Some(icon) =
            NSImage::imageWithSystemSymbolName_accessibilityDescription(&symbol, Some(a11y))
        {
            alert.setIcon(Some(&icon));
        }

        // Editable combobox: behaves like an `NSTextField` for typing
        // (same defaults — editable, single-line, bezeled — because
        // `NSComboBox` inherits from `NSTextField`) but exposes a dropdown
        // chevron showing the user's recent URLs as quick-pick rows.
        let field_frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(ACCESSORY_FIELD_W, ACCESSORY_FIELD_H),
        );
        let combobox: Retained<NSComboBox> =
            NSComboBox::initWithFrame(NSComboBox::alloc(mtm), field_frame);
        combobox.setNumberOfVisibleItems(COMBOBOX_VISIBLE_ITEMS);

        // Populate the dropdown with the persisted history (most-recent
        // first — see `storage::load_recent_urls`). Each
        // `addItemWithObjectValue:` call takes any `id` (Objective-C
        // object reference); we pass `NSString`s, the natural object value
        // for a URL-typed combobox. We hold the `NSString`s in a `Vec` so
        // the AppKit retain count is the only thing keeping them alive
        // after the call returns — the locals would otherwise drop at the
        // end of each loop iteration before AppKit could observe the
        // strings. (Each `addItemWithObjectValue:` retains internally, so
        // the `Vec` could in principle drop before `runModal`; keeping it
        // until the end of the unsafe block is the conservatively-safe
        // choice and costs nothing.)
        let recent = crate::storage::load_recent_urls();
        let _ns_recent: Vec<Retained<NSString>> = recent
            .iter()
            .map(|url| {
                let ns = NSString::from_str(url);
                combobox.addItemWithObjectValue(&ns);
                ns
            })
            .collect();

        // `setAccessoryView:` takes `Option<&NSView>`. `NSComboBox` →
        // `NSTextField` → `NSControl` → `NSView`, so the upcast goes
        // through objc2's `Deref` chain just like the previous
        // `NSTextField` accessory did.
        alert.setAccessoryView(Some(&combobox));

        // First button = "Open" → bound to NS_ALERT_FIRST_BUTTON_RETURN
        // (1000). Second = "Cancel" → bound to NSAlertSecondButtonReturn
        // (1001) and gets the Escape key equivalent automatically because
        // its title is exactly "Cancel" (AppKit convention).
        let _: Retained<AnyObject> = msg_send![&*alert, addButtonWithTitle: ns_string!("Open")];
        let _: Retained<AnyObject> = msg_send![&*alert, addButtonWithTitle: ns_string!("Cancel")];

        // `runModal` returns `NSModalResponse` (a typedef for `NSInteger` /
        // Rust `isize`); compare directly against the OK return code.
        let response = alert.runModal();
        if response != NS_ALERT_FIRST_BUTTON_RETURN {
            return None;
        }

        // `stringValue` is inherited from `NSTextField` — returns whatever
        // the user typed (or selected from the dropdown, which AppKit
        // copies into the field on selection).
        let value: Retained<NSString> = combobox.stringValue();
        Some(value.to_string())
    }
}
