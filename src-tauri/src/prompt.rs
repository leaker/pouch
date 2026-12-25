//! Asks for an address (macOS): at startup if `hook.conf.toml` names none, and
//! with Cmd+N.

use objc2::rc::Retained;
use objc2::MainThreadOnly;
use objc2_app_kit::{NSComboBox, NSScreen};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use tauri::AppHandle;
use url::Url;

use crate::{address, alert, recent, window};

/// Wide enough to check a long address, such as a login link, at a glance.
const FIELD_WIDTH: f64 = 1280.0;
const FIELD_HEIGHT: f64 = 28.0;
/// What the message box needs around the field, and a gap to the screen edges.
const MARGIN: f64 = 160.0;
/// How many addresses the dropdown shows before it scrolls.
const DROPDOWN_ROWS: isize = 8;

/// Ask for an address and open it in a new window.
pub(crate) fn new_window(app: &AppHandle) {
    let Some(url) = ask("New Window", "Enter a web address.") else {
        return;
    };
    if let Err(e) = window::open(app, url) {
        tracing::warn!(target: "hook", "[prompt] no window: {e}");
    }
}

/// Ask for the first address. Mistakes in the config file can be the reason why
/// there is none. `None` means that the user cancelled.
pub(crate) fn welcome(mistakes: Option<String>) -> Option<Url> {
    let reason = mistakes.map_or_else(String::new, |mistakes| {
        format!("There are mistakes in hook.conf.toml:\n\n{mistakes}\n\n")
    });
    let message = format!("{reason}Enter a web address to open.");
    ask("Welcome to Pouch", &message)
}

/// Ask until the answer is an address or the user cancels.
fn ask(title: &str, message: &str) -> Option<Url> {
    let mut message = message.to_owned();
    let mut typed = String::new();
    loop {
        typed = show(title, &message, &typed)?;
        match address::parse(&typed) {
            Ok(url) => {
                // As typed rather than as parsed, so that the dropdown shows
                // what the user knows.
                recent::add(typed.trim());
                return Some(url);
            }
            Err(e) => message = e.to_string(),
        }
    }
}

/// Show the prompt once, with `typed` in its field, and return what the field
/// contains when the user presses "Open".
fn show(title: &str, message: &str, typed: &str) -> Option<String> {
    let mtm = MainThreadMarker::new()?;
    let alert = alert::new(mtm, title, message, &["Open", "Cancel"]);
    alert::set_symbol(&alert, "globe");

    let screen = NSScreen::mainScreen(mtm).map(|screen| screen.visibleFrame().size.width);
    let width = screen.map_or(FIELD_WIDTH, |screen| FIELD_WIDTH.min(screen - MARGIN));
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, FIELD_HEIGHT));
    let field: Retained<NSComboBox> = NSComboBox::initWithFrame(NSComboBox::alloc(mtm), frame);
    field.setNumberOfVisibleItems(DROPDOWN_ROWS);
    for url in recent::urls() {
        // SAFETY: a combo box without a formatter shows strings.
        unsafe { field.addItemWithObjectValue(&NSString::from_str(&url)) };
    }
    field.setStringValue(&NSString::from_str(typed));
    alert.setAccessoryView(Some(&field));
    alert.window().setInitialFirstResponder(Some(&field));

    alert::run(&alert).then(|| field.stringValue().to_string())
}
