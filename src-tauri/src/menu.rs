//! The menu bar (macOS). Windows has none: Tauri would put it into the window,
//! above the page. There, WebView2 opens the DevTools with F12, and an update
//! announces itself.

use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSWorkspace};
use objc2_foundation::{ns_string, MainThreadMarker, NSURL};
use tauri::menu::{
    AboutMetadata, Menu, MenuBuilder, MenuEvent, MenuItem, MenuItemBuilder, PredefinedMenuItem,
    SubmenuBuilder, HELP_SUBMENU_ID, WINDOW_SUBMENU_ID,
};
use tauri::{AppHandle, Wry};

use crate::browse::{self, Action, Zoom};
use crate::{prompt, titlebar, updater, util, window};

// The entries that Pouch handles itself; macOS does the others.
const CHECK_FOR_UPDATES: &str = "pouch.check_for_updates";
const NEW_WINDOW: &str = "pouch.new_window";
const TOGGLE_DEVTOOLS: &str = "pouch.toggle_devtools";
const RELOAD_CONFIG: &str = "pouch.reload_config";
const REVEAL_FOLDER: &str = "pouch.reveal_folder";
const HELP: &str = "pouch.help";

/// The entries for the page in the front window.
const RELOAD: &str = "pouch.page.reload";
const RELOAD_FROM_ORIGIN: &str = "pouch.page.reload_from_origin";
const BACK: &str = "pouch.page.back";
const FORWARD: &str = "pouch.page.forward";
const FIND: &str = "pouch.page.find";
const FIND_NEXT: &str = "pouch.page.find_next";
const FIND_PREVIOUS: &str = "pouch.page.find_previous";
const PRINT: &str = "pouch.page.print";
const ACTUAL_SIZE: &str = "pouch.page.actual_size";
const ZOOM_IN: &str = "pouch.page.zoom_in";
const ZOOM_IN_TOO: &str = "pouch.page.zoom_in_too";
const ZOOM_IN_TEXT: &str = "Zoom In";
const ZOOM_OUT: &str = "pouch.page.zoom_out";

/// The name in the menu. The one in `package_info()` is Cargo's, in lower case.
const NAME: &str = "Pouch";

pub(crate) fn build(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let entry = |id, text, keys: Option<&str>| -> tauri::Result<MenuItem<Wry>> {
        let entry = MenuItemBuilder::with_id(id, text);
        match keys {
            Some(keys) => entry.accelerator(keys),
            None => entry,
        }
        .build(app)
    };

    let about = AboutMetadata {
        name: Some(NAME.to_owned()),
        version: Some(app.package_info().version.to_string()),
        ..Default::default()
    };
    let named = |verb: &str| format!("{verb} {NAME}");
    let pouch = SubmenuBuilder::new(app, NAME)
        .item(&PredefinedMenuItem::about(
            app,
            Some(&named("About")),
            Some(about),
        )?)
        .item(&entry(CHECK_FOR_UPDATES, "Check for Updates…", None)?)
        .separator()
        .services()
        .separator()
        .item(&PredefinedMenuItem::hide(app, Some(&named("Hide")))?)
        .hide_others()
        .show_all()
        .separator()
        .item(&PredefinedMenuItem::quit(app, Some(&named("Quit")))?)
        .build()?;

    let file = SubmenuBuilder::new(app, "File")
        .item(&entry(NEW_WINDOW, "New Window", Some("Cmd+N"))?)
        .separator()
        .close_window()
        .separator()
        .item(&entry(PRINT, "Print…", Some("Cmd+P"))?)
        .build()?;

    let edit = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .separator()
        .select_all()
        .separator()
        .item(&entry(FIND, "Find…", Some("Cmd+F"))?)
        .item(&entry(FIND_NEXT, "Find Next", Some("Cmd+G"))?)
        .item(&entry(FIND_PREVIOUS, "Find Previous", Some("Cmd+Shift+G"))?)
        .build()?;

    let view = SubmenuBuilder::new(app, "View")
        .item(&entry(RELOAD, "Reload Page", Some("Cmd+R"))?)
        .item(&entry(
            RELOAD_FROM_ORIGIN,
            "Reload Page Without Cache",
            Some("Cmd+Shift+R"),
        )?)
        .separator()
        .item(&entry(ACTUAL_SIZE, "Actual Size", Some("Cmd+0"))?)
        // See `complete`.
        .item(&entry(ZOOM_IN, ZOOM_IN_TEXT, Some("Cmd+NumpadAdd"))?)
        .item(&entry(ZOOM_IN_TOO, ZOOM_IN_TEXT, Some("Cmd+="))?)
        .item(&entry(ZOOM_OUT, "Zoom Out", Some("Cmd+-"))?)
        .separator()
        .item(&entry(TOGGLE_DEVTOOLS, "Toggle DevTools", Some("F12"))?)
        .item(&entry(
            REVEAL_FOLDER,
            "Reveal Pouch Folder in Finder",
            Some("Cmd+Shift+O"),
        )?)
        .separator()
        .item(&entry(
            RELOAD_CONFIG,
            "Restart and Reload Config",
            Some("Cmd+Alt+R"),
        )?)
        .build()?;

    let history = SubmenuBuilder::new(app, "History")
        .item(&entry(BACK, "Back", Some("Cmd+["))?)
        .item(&entry(FORWARD, "Forward", Some("Cmd+]"))?)
        .build()?;

    // By this id, Tauri tells macOS to list the open windows here.
    let window = SubmenuBuilder::with_id(app, WINDOW_SUBMENU_ID, "Window")
        .minimize()
        .maximize()
        .build()?;

    // By this id, macOS adds its search field for the menus.
    let help = SubmenuBuilder::with_id(app, HELP_SUBMENU_ID, "Help")
        .item(&entry(HELP, &format!("{NAME} Help"), None)?)
        .build()?;

    MenuBuilder::new(app)
        .items(&[&pouch, &file, &edit, &view, &history, &window, &help])
        .build()
}

/// Make `+` and `=` do the same with Cmd, once the menu bar is there. Which of
/// them needs Shift depends on the keyboard, so an entry for each is needed. The
/// second one stays out of sight.
pub(crate) fn complete(mtm: MainThreadMarker) {
    let menus = NSApplication::sharedApplication(mtm).mainMenu();
    let menus = menus.iter().flat_map(|bar| bar.itemArray());
    let entries = menus
        .filter_map(|menu| menu.submenu())
        .flat_map(|menu| menu.itemArray())
        .filter(|entry| entry.title().to_string() == ZOOM_IN_TEXT);
    for entry in entries {
        if entry.keyEquivalent().to_string() == "+" {
            // Not only the one on the number pad.
            entry.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        } else {
            entry.setAllowsKeyEquivalentWhenHidden(true);
            entry.setHidden(true);
        }
    }
}

/// The user has chosen an entry.
pub(crate) fn choose(app: &AppHandle, event: MenuEvent) {
    match event.id().as_ref() {
        CHECK_FOR_UPDATES => {
            tauri::async_runtime::spawn(updater::check_interactive(app.clone()));
        }
        NEW_WINDOW => prompt::new_window(app),
        TOGGLE_DEVTOOLS => {
            if let Some(window) = window::front(app) {
                titlebar::toggle_devtools(&window);
            }
        }
        RELOAD_CONFIG => crate::reload_from_config(app),
        HELP => open_help(),
        REVEAL_FOLDER => {
            if let Err(e) = util::reveal_pouch_folder() {
                tracing::warn!(target: "hook", "[menu] the folder did not open: {e}");
            }
        }
        id => {
            let action = match id {
                RELOAD => Action::Reload,
                RELOAD_FROM_ORIGIN => Action::ReloadFromOrigin,
                BACK => Action::Back,
                FORWARD => Action::Forward,
                PRINT => Action::Print,
                FIND => Action::Find,
                FIND_NEXT => Action::FindNext,
                FIND_PREVIOUS => Action::FindPrevious,
                ACTUAL_SIZE => Action::Zoom(Zoom::Reset),
                ZOOM_IN | ZOOM_IN_TOO => Action::Zoom(Zoom::In),
                ZOOM_OUT => Action::Zoom(Zoom::Out),
                _ => return,
            };
            if let Some(window) = window::front(app) {
                browse::act(&window, action);
            }
        }
    }
}

/// Show README.md in the browser of the user.
fn open_help() {
    let page = ns_string!(concat!(env!("CARGO_PKG_REPOSITORY"), "#readme"));
    let opened = NSURL::URLWithString(page).is_some_and(|url| {
        let workspace = NSWorkspace::sharedWorkspace();
        workspace.openURL(&url)
    });
    if !opened {
        tracing::warn!(target: "hook", "[menu] {page} did not open");
    }
}
