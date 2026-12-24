//! Pouch's own dialogs.
//!
//! - [`tell`] and [`ask`] show a message while everything else goes on.
//! - The "New Window" prompt (macOS) is a native `NSAlert` carrying an
//!   `NSComboBox` that asks for an http(s) URL and, on OK, opens it as an
//!   additional `WebviewWindow`. Its dropdown lists the recently submitted
//!   URLs ([`crate::recent`]).

use tauri::AppHandle;

/// Show a message with an "OK" button and wait until it is closed.
#[cfg(target_os = "macos")]
pub(crate) async fn tell(app: &AppHandle, title: &str, message: &str) {
    show(app, title, message, &["OK"]).await;
}

/// Ask something with two buttons; true when the first one was pressed.
#[cfg(target_os = "macos")]
pub(crate) async fn ask(app: &AppHandle, title: &str, message: &str, yes: &str, no: &str) -> bool {
    show(app, title, message, &[yes, no]).await
}

/// Ask something with two buttons; true when the first one was pressed.
#[cfg(target_os = "windows")]
pub(crate) async fn ask(_app: &AppHandle, title: &str, message: &str, yes: &str, no: &str) -> bool {
    use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
    let answer = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(message)
        .set_buttons(MessageButtons::OkCancelCustom(yes.into(), no.into()))
        .show()
        .await;
    answer == MessageDialogResult::Custom(yes.into())
}

/// Show a message on the window in front, or by itself if there is none; true
/// when the first button was pressed.
#[cfg(target_os = "macos")]
async fn show(app: &AppHandle, title: &str, message: &str, buttons: &[&str]) -> bool {
    let (sender, answer) = tokio::sync::oneshot::channel();
    let title = title.to_owned();
    let message = message.to_owned();
    let buttons: Vec<String> = buttons.iter().map(ToString::to_string).collect();
    let handle = app.clone();
    let shown = app.run_on_main_thread(move || {
        let mtm = MainThreadMarker::new().expect("Tauri runs this on the main thread");
        let buttons: Vec<&str> = buttons.iter().map(String::as_str).collect();
        let alert = alert::new(mtm, &title, &message, &buttons);
        let answer = move |yes| {
            let _ = sender.send(yes);
        };
        match window::front(&handle).and_then(|window| window::ns_window(&window).ok()) {
            Some(window) => alert::show_on(&alert, &window, answer),
            None => answer(alert::run(&alert)),
        }
    });
    if let Err(e) = shown {
        tracing::warn!(target: "hook", "[dialog] could not be shown: {e}");
    }
    answer.await.unwrap_or(false)
}

#[cfg(target_os = "macos")]
use objc2::{rc::Retained, MainThreadOnly};
#[cfg(target_os = "macos")]
use objc2_app_kit::NSComboBox;
#[cfg(target_os = "macos")]
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

#[cfg(target_os = "macos")]
use crate::{alert, window};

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
        Ok(_) => crate::recent::add(trimmed),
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
    let alert = alert::new(mtm, title, info, &["Open", "Cancel"]);
    alert::set_symbol(&alert, "globe");

    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(ACCESSORY_FIELD_W, ACCESSORY_FIELD_H),
    );
    let combobox: Retained<NSComboBox> = NSComboBox::initWithFrame(NSComboBox::alloc(mtm), frame);
    combobox.setNumberOfVisibleItems(COMBOBOX_VISIBLE_ITEMS);
    for url in crate::recent::urls() {
        // SAFETY: a combo box without a formatter takes any string.
        unsafe { combobox.addItemWithObjectValue(&NSString::from_str(&url)) };
    }
    alert.setAccessoryView(Some(&combobox));

    alert::run(&alert).then(|| combobox.stringValue().to_string())
}
