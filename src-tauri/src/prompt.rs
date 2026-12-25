//! Asks for an address (macOS): at startup if `hook.conf.toml` names none, and
//! with Cmd+N.

use objc2::rc::Retained;
use objc2::MainThreadOnly;
use objc2_app_kit::{NSComboBox, NSScreen};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use tauri::AppHandle;
use url::Url;

use crate::{address, alert, recent, util, window};

/// Wide enough to check a long address, such as a login link, at a glance.
const FIELD_WIDTH: f64 = 1280.0;
const FIELD_HEIGHT: f64 = 28.0;
/// What the message box needs around the field, and a gap to the screen edges.
const MARGIN: f64 = 160.0;
/// How many addresses the dropdown shows before it scrolls.
const DROPDOWN_ROWS: isize = 8;

/// Ask for an address and open it in a new window.
pub(crate) fn new_window(app: &AppHandle) {
    let Some(url) = ask("New Window", "Enter a web address.", false) else {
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
    let message = format!(
        "{reason}Enter a web address to open. For pages that open at every start, add them to \
         hook.conf.toml."
    );
    ask("Welcome to Pouch", &message, true)
}

/// Ask until the answer is an address or the user cancels. `with_folder` adds a
/// button for the folder with `hook.conf.toml`.
fn ask(title: &str, message: &str, with_folder: bool) -> Option<Url> {
    let mut message = message.to_owned();
    let mut typed = String::new();
    loop {
        let answer;
        (answer, typed) = show(title, &message, &typed, with_folder)?;
        match answer {
            Answer::Open => {}
            Answer::Folder => {
                if let Err(e) = util::reveal_pouch_folder() {
                    tracing::warn!(target: "hook", "[prompt] the folder did not open: {e}");
                }
                continue;
            }
            Answer::Cancel => return None,
        }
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

enum Answer {
    Open,
    Folder,
    Cancel,
}

/// Show the prompt once, with `typed` in its field, and return the button that
/// the user presses and what the field contains then.
fn show(title: &str, message: &str, typed: &str, with_folder: bool) -> Option<(Answer, String)> {
    let mtm = MainThreadMarker::new()?;
    let buttons: &[&str] = if with_folder {
        &["Open", "Open Folder", "Cancel"]
    } else {
        &["Open", "Cancel"]
    };
    let alert = alert::new(mtm, title, message, buttons);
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

    let answer = match alert::choose(&alert) {
        0 => Answer::Open,
        1 if with_folder => Answer::Folder,
        _ => Answer::Cancel,
    };
    Some((answer, field.stringValue().to_string()))
}
