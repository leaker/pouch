//! The menu bar (macOS). Windows has none: Tauri would put it into the window,
//! above the page. There, WebView2 opens the DevTools with F12, and an update
//! announces itself.

use tauri::menu::{
    AboutMetadata, Menu, MenuBuilder, MenuEvent, MenuItem, MenuItemBuilder, PredefinedMenuItem,
    SubmenuBuilder, WINDOW_SUBMENU_ID,
};
use tauri::{AppHandle, Wry};

use crate::{prompt, titlebar, updater, util, window};

// The entries that Pouch handles itself; macOS does the others.
const CHECK_FOR_UPDATES: &str = "pouch.check_for_updates";
const NEW_WINDOW: &str = "pouch.new_window";
const OPEN_DEVTOOLS: &str = "pouch.open_devtools";
const RELOAD: &str = "pouch.reload";
const REVEAL_FOLDER: &str = "pouch.reveal_folder";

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
        .item(&entry(NEW_WINDOW, "New Window", Some("CmdOrCtrl+N"))?)
        .separator()
        .close_window()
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
        .build()?;

    let view = SubmenuBuilder::new(app, "View")
        .item(&entry(OPEN_DEVTOOLS, "Open DevTools", Some("F12"))?)
        .item(&entry(
            REVEAL_FOLDER,
            "Reveal Pouch Folder in Finder",
            Some("CmdOrCtrl+Shift+O"),
        )?)
        .separator()
        .item(&entry(RELOAD, "Reload from Config", Some("CmdOrCtrl+R"))?)
        .build()?;

    // By this id, Tauri tells macOS to list the open windows here.
    let window = SubmenuBuilder::with_id(app, WINDOW_SUBMENU_ID, "Window")
        .minimize()
        .maximize()
        .separator()
        .close_window()
        .build()?;

    MenuBuilder::new(app)
        .items(&[&pouch, &file, &edit, &view, &window])
        .build()
}

/// The user has chosen an entry.
pub(crate) fn choose(app: &AppHandle, event: MenuEvent) {
    match event.id().as_ref() {
        CHECK_FOR_UPDATES => {
            tauri::async_runtime::spawn(updater::check_interactive(app.clone()));
        }
        NEW_WINDOW => prompt::new_window(app),
        OPEN_DEVTOOLS => {
            if let Some(window) = window::front(app) {
                titlebar::toggle_devtools(&window);
            }
        }
        RELOAD => crate::reload_from_config(app),
        REVEAL_FOLDER => {
            if let Err(e) = util::reveal_pouch_folder() {
                tracing::warn!(target: "hook", "[menu] the folder did not open: {e}");
            }
        }
        _ => {}
    }
}
