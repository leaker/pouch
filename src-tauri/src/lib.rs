//! Pouch — library entry point.
//!
//! Wires up the v2 native interception path:
//! - Loads `hook.conf.toml` (via [`config::load`]) into a [`config::Config`]
//!   captured by `move` into the `setup` closure. There is no front-end and
//!   no IPC, so the config never needs to live in Tauri's state map.
//! - Calls [`hook::platform::install_global`] *before* building the webview.
//!   Currently a no-op on every supported platform: macOS uses the MITM
//!   proxy (started right after this call) and Windows attaches its WebView2
//!   handler per-webview in `install_for_webview`. Kept as a slot for future
//!   global-scope hooks. See `hook/platform/mod.rs`.
//! - Builds the main `WebviewWindow` programmatically with
//!   `WebviewUrl::External(<first startup_urls entry>)` so the webview
//!   navigates straight to the upstream origin; no frontend trampoline page
//!   exists. The all-frame initialization script carrying the URL-rule JS
//!   dispatcher (see [`inject`]) runs on every document navigation, so
//!   user-supplied `inject/*.js` rules can apply to the live target site and
//!   matching iframe URLs without duplicating non-matching scripts.
//!   We deliberately do NOT call `.title(...)` so the upstream `<title>` wins.
//!   To actually propagate `document.title` -> window title we register
//!   [`tauri::webview::WebviewWindowBuilder::on_document_title_changed`],
//!   which Tauri v2 wires to the underlying wry/`WKWebView` title KVO on
//!   macOS and `DocumentTitleChanged` on WebView2; the closure simply calls
//!   `window.set_title(&title)`. No JS injection or IPC is required for
//!   this — see <https://docs.rs/tauri/2.9.5/tauri/webview/struct.WebviewWindowBuilder.html#method.on_document_title_changed>.
//! - Calls [`hook::platform::install_for_webview`] *after* the webview is
//!   built so the Windows WebView2 `WebResourceRequested` handler can attach
//!   to the live controller (macOS `install_for_webview` is a no-op).

pub mod bootstrap;
pub mod cache_store;
pub mod config;
pub mod dialog;
#[cfg(target_os = "macos")]
mod drag_drop;
pub mod hook;
pub mod http_fetcher;
pub mod inject;
pub mod migrate;
#[cfg(target_os = "macos")]
mod mitm;
pub mod storage;
#[cfg(target_os = "macos")]
mod titlebar;
pub mod updater;
pub mod util;

#[cfg(target_os = "macos")]
use tauri::menu::{
    AboutMetadata, MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder,
};
use tauri::{
    webview::PageLoadEvent, AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
};

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::config::{WindowDimensions, WindowDimensionsMode};
use crate::storage::WindowState;
use crate::util::{DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH};
use tracing_subscriber::{fmt::time::ChronoLocal, EnvFilter};

const DEFAULT_APP_LOG_FILTER: &str = "hook=info,pouch_lib=info,pouch=info";
const APP_LOG_TARGETS: &[&str] = &["hook", "pouch_lib", "pouch"];

/// Menu item id for the "Open DevTools" entry. Matched in `on_menu_event` to
/// dispatch into [`tauri::WebviewWindow::open_devtools`]. macOS-only because
/// Pouch no longer registers a window menu on Windows (it sat inside the
/// title bar and cluttered the UI); Windows users still get DevTools via
/// WebView2's built-in Ctrl+Shift+I shortcut, which is active whenever
/// `.devtools(true)` is set on the `WebviewWindowBuilder`.
#[cfg(target_os = "macos")]
const MENU_ID_OPEN_DEVTOOLS: &str = "pouch.open_devtools";

/// Menu item id for the macOS "Check for Updates…" entry, placed in the
/// App submenu right after About (matches Apple HIG). On click, dispatches
/// into [`updater::check_interactive`] which always shows a dialog
/// regardless of result, running the full `tauri-plugin-updater`
/// download-and-install dance for `.app` installs (non-installed layouts
/// fall through to a release-page notice). macOS-only: Windows runs the
/// silent startup + 24h background check (see `updater::check_silent`)
/// and has no manual entry point — the absence of a window menu on
/// Windows is intentional, see the `setup` builder comments below.
#[cfg(target_os = "macos")]
const MENU_ID_CHECK_FOR_UPDATES: &str = "pouch.check_for_updates";

/// Placeholder title shown while a navigation is in flight. Set
/// immediately after `build()` (see main + extra window paths) and
/// re-asserted on `PageLoadEvent::Started`. The `Finished` arm of
/// [`page_load_handler`] uses this exact string as the marker for
/// "the page never set its own `<title>`": if the current window title
/// still starts with this prefix when `Finished` fires, the page didn't
/// produce a real title and we fall back to the host string; otherwise
/// the `on_document_title_changed` listener already swapped in the real
/// `<title>` and we leave it alone. Centralised as a constant so
/// dialog.rs / lib.rs (initial set) and the Started/Finished arms here
/// can never drift apart and silently break the marker check.
pub(crate) const LOADING_TITLE: &str = "\u{23f3} Loading...";

/// Menu item id for the macOS-only "File → New Window" entry (Cmd+N). Pops
/// up a native `NSAlert` text-input prompt asking for a URL and, on OK,
/// opens that URL as an additional `WebviewWindow` sharing cookies / cache
/// with the main window. macOS-only because the prompt UI is hand-rolled
/// against `NSAlert` + `NSTextField`; Windows would need a separate
/// implementation that we don't currently ship.
#[cfg(target_os = "macos")]
const MENU_ID_NEW_WINDOW: &str = "pouch.new_window";

/// Menu item id for the macOS-only "Reveal Pouch Folder in Finder" entry
/// (Cmd+Shift+O). The title is also a paired `NSButton` accessory in the
/// titlebar — both routes call [`util::reveal_pouch_folder`].
#[cfg(target_os = "macos")]
const MENU_ID_REVEAL_FOLDER: &str = "pouch.reveal_folder";

/// Menu item id for the macOS-only "Reload from Config" entry (Cmd+R).
/// Paired with the `arrow.clockwise` titlebar button — both call
/// [`reload_from_config`], which restarts the application via
/// [`AppHandle::restart`] so changes to `hook.conf.toml` and `inject/*.js`
/// take effect on the fresh launch. macOS-only because the paired titlebar
/// button is macOS-only; on Windows there's no analogous accessory and the
/// keep-it-uniform argument from the reveal entry applies here too.
#[cfg(target_os = "macos")]
const MENU_ID_RELOAD: &str = "pouch.reload";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing();
    install_panic_hook();

    let builder = tauri::Builder::default()
        // Updater plugin — registered before the menu / setup hooks so
        // `app.updater()` is available by the time the silent check task
        // (spawned in `setup`) wakes up. Configured via
        // `tauri.conf.json -> plugins.updater` and gated by the
        // `hook.conf.toml -> [updater]` section read inside
        // `updater::check_silent`.
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Cross-platform message dialogs. Used today only by the
        // `updater` module's interactive / error paths; the existing
        // hand-rolled NSAlert in `dialog.rs` (text-input prompt) is
        // macOS-only and still preferred there for the comboboxed URL
        // entry — see that file's module doc for the rationale.
        .plugin(tauri_plugin_dialog::init())
        // Shell::open is used by the updater UI on both platforms:
        //   - Windows portable "Open release page" button in
        //     `updater::prompt_windows_update`.
        //   - macOS "Open release page" button on the friendly
        //     check-failed dialog in `updater::check_interactive_macos`
        //     (rc cycle latest.json 404 fallback, etc.).
        // Registering cross-platform keeps both paths self-contained.
        .plugin(tauri_plugin_shell::init());

    // Windows-only: clipboard plugin backs the Scoop "Copy command"
    // button in `updater::prompt_windows_update` — writes
    // `scoop update pouch` via `ClipboardExt::write_text`. macOS never
    // reaches that code path (it uses `tauri-plugin-updater`'s full
    // download-and-install flow), so the plugin stays Windows-only.
    #[cfg(target_os = "windows")]
    let builder = builder.plugin(tauri_plugin_clipboard_manager::init());

    // macOS-only: register the standard <App>/File/Edit/View/Window menu
    // bar. macOS users expect a native system menu bar (it lives at the
    // top of the screen, not inside the window), so registering it costs
    // nothing UI-wise and gives us the App submenu / Cmd+Q / Cmd+H /
    // Cmd+W / copy-paste / window-list-in-Window-menu chrome that Apple
    // HIG users rely on. The slot also hosts "Check for Updates…" (right
    // after About per HIG), "Reveal Pouch Folder", "Reload from Config",
    // "New Window", and the F12 / DevTools toggle.
    //
    // Windows deliberately gets NO `.menu(...)` registration: Tauri puts
    // the window menu *inside* the title bar on Windows, which clutters
    // the otherwise-clean Pouch UI and conflicts with the upstream
    // page's chrome. Side effect: the "Check for Updates…" manual entry
    // is unreachable on Windows — the silent startup + 24h background
    // check in `setup` is the only update path, and it prompts
    // automatically when a newer release is published (see
    // `updater::check_silent_windows` / `prompt_windows_update`).
    // DevTools on Windows remain reachable via WebView2's built-in
    // Ctrl+Shift+I shortcut, active because every `WebviewWindowBuilder`
    // sets `.devtools(true)`.
    //
    // `Builder::menu` and `Builder::on_menu_event` both return `Self`
    // (Tauri v2 builder pattern), so cfg-gating the chain keeps the
    // builder type identical on both platforms.
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(|handle| {
            let open_devtools = MenuItemBuilder::with_id(MENU_ID_OPEN_DEVTOOLS, "Open DevTools")
                .accelerator("F12")
                .build(handle)?;

            // "Check for Updates…" — placed in the App submenu right
            // after About per Apple HIG. Dispatches to
            // `updater::check_interactive`, which handles dev / portable
            // / installed-.app layouts (the latter runs the full
            // tauri-plugin-updater download-and-install flow; the others
            // surface a release-page notice instead of failing).
            let check_for_updates =
                MenuItemBuilder::with_id(MENU_ID_CHECK_FOR_UPDATES, "Check for Updates\u{2026}")
                    .build(handle)?;

            let reveal_folder =
                MenuItemBuilder::with_id(MENU_ID_REVEAL_FOLDER, "Reveal Pouch Folder in Finder")
                    .accelerator("CmdOrCtrl+Shift+O")
                    .build(handle)?;
            let reload = MenuItemBuilder::with_id(MENU_ID_RELOAD, "Reload from Config")
                .accelerator("CmdOrCtrl+R")
                .build(handle)?;
            let view = SubmenuBuilder::new(handle, "View")
                .item(&open_devtools)
                .item(&reveal_folder)
                .separator()
                .item(&reload)
                .build()?;

            let new_window = MenuItemBuilder::with_id(MENU_ID_NEW_WINDOW, "New Window")
                .accelerator("CmdOrCtrl+N")
                .build(handle)?;

            let pkg = handle.package_info();
            // Display name shown in the macOS menu bar — must match the
            // `productName` in `tauri.conf.json` ("Pouch") and the
            // bundle name macOS displays in About / Hide / Quit, so the
            // three menu entries read consistently. We deliberately do
            // NOT use `pkg.name` here: that comes from Cargo's
            // `package.name` ("pouch", lowercase per cargo convention)
            // and would render "Hide pouch" / "Quit pouch" with a
            // lowercase 'p' next to "About Pouch".
            let product_name = "Pouch";
            let about_metadata = AboutMetadata {
                name: Some(product_name.to_string()),
                version: Some(pkg.version.to_string()),
                ..Default::default()
            };

            // <AppName> menu — Apple HIG-standard layout. Tauri
            // automatically labels this submenu using the running
            // process name on macOS (NSApp swaps in the bundle name),
            // so the title we pass is just a placeholder.
            //
            // "Check for Updates…" is inserted directly after About
            // (separated by a divider) per Apple HIG.
            let app_submenu = SubmenuBuilder::new(handle, product_name)
                .item(&PredefinedMenuItem::about(
                    handle,
                    Some(&format!("About {product_name}")),
                    Some(about_metadata),
                )?)
                .item(&check_for_updates)
                .separator()
                .services()
                .separator()
                .item(&PredefinedMenuItem::hide(
                    handle,
                    Some(&format!("Hide {product_name}")),
                )?)
                .hide_others()
                .show_all()
                .separator()
                .item(&PredefinedMenuItem::quit(
                    handle,
                    Some(&format!("Quit {product_name}")),
                )?)
                .build()?;

            let file = SubmenuBuilder::new(handle, "File")
                .item(&new_window)
                .separator()
                .close_window()
                .build()?;

            let edit = SubmenuBuilder::new(handle, "Edit")
                .cut()
                .copy()
                .paste()
                .separator()
                .select_all()
                .build()?;

            // Tagging this submenu with `WINDOW_SUBMENU_ID` is the
            // key step that hands ownership to NSApp: Tauri's
            // `init_app_menu` (see tauri/src/app.rs) looks up this
            // id and calls `set_as_windows_menu_for_nsapp()`, which
            // in turn makes macOS auto-populate the running window
            // list (with `Cmd+`` cycling and a checkmark on the
            // focused window) and append items like "Bring All to
            // Front" — none of which we have to track ourselves.
            let window = SubmenuBuilder::with_id(handle, tauri::menu::WINDOW_SUBMENU_ID, "Window")
                .minimize()
                .maximize()
                .separator()
                .close_window()
                .build()?;

            MenuBuilder::new(handle)
                .item(&app_submenu)
                .item(&file)
                .item(&edit)
                .item(&view)
                .item(&window)
                .build()
        })
        .on_menu_event(|app, event| {
            if event.id() == MENU_ID_OPEN_DEVTOOLS {
                // Toggle (open / close) so F12 / menu match the
                // titlebar button's behaviour. `is_devtools_open` and
                // `close_devtools` require the `devtools` Cargo feature
                // (or `debug_assertions`) on `tauri`; pouch enables
                // `devtools` unconditionally — see Cargo.toml.
                //
                // Multi-window: target the **focused window** so F12 acts
                // on whichever window the user is looking at. Falls back
                // to `"main"` if no window is focused (rare — e.g.
                // accelerator fired while focus is in another app's
                // window which somehow got the keystroke). We can't use
                // `Manager::get_focused_window` directly because that's
                // gated on Tauri's `unstable` feature; iterating
                // `webview_windows()` and matching `is_focused()` is the
                // stable equivalent (cheap — typically a small map).
                let target = focused_webview_window(app).or_else(|| app.get_webview_window("main"));
                if let Some(webview) = target {
                    let was_open = webview.is_devtools_open();
                    if was_open {
                        webview.close_devtools();
                    } else {
                        webview.open_devtools();
                    }
                    // Mirror the new state on the titlebar accessory
                    // button so the icon stays in sync regardless of
                    // which trigger (button / F12 / menu) flipped it.
                    titlebar::update_devtools_button_image(webview.label(), !was_open);
                }
            }
            if event.id() == MENU_ID_REVEAL_FOLDER {
                if let Err(e) = util::reveal_pouch_folder() {
                    tracing::warn!(
                        target: "hook",
                        "[menu] reveal_pouch_folder failed: {e}"
                    );
                }
            }
            // Reload menu / titlebar button: restart the application so
            // changes to hook.conf.toml and inject/*.js take effect on
            // the fresh launch — see `reload_from_config` doc / README §2.5.
            if event.id() == MENU_ID_RELOAD {
                reload_from_config(app);
            }
            // File → New Window: pop a native NSAlert prompt for a URL
            // and open it as an additional `WebviewWindow`.
            if event.id() == MENU_ID_NEW_WINDOW {
                dialog::show_new_window_dialog(app);
            }
            // "Check for Updates…" — macOS-only; Windows has no manual
            // entry (the silent startup + 24h background check is the
            // only update path on Windows). Runs on the tauri async
            // runtime so the blocking dialog inside `prompt_and_install`
            // is off the main thread (a hard requirement spelled out by
            // the dialog plugin's `blocking_show` docs).
            if event.id() == MENU_ID_CHECK_FOR_UPDATES {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    updater::check_interactive(app_handle).await;
                });
            }
        });

    let build_result = builder
        .setup(|app| {
            // 0a. One-shot migration: v2.0.x Windows release builds stored
            //     `hook.conf.toml`, `inject/`, and `overrides/` next to
            //     `pouch.exe`. v2.1.0 moves them to `%APPDATA%\Pouch\` so
            //     user data survives scoop upgrades. Runs once (guarded by
            //     a `.migrated-from-portable` marker file) and is a no-op
            //     on macOS / dev builds.
            migrate::migrate_legacy_windows_data();

            // 0b. First-run bootstrap: on macOS prod the user-data
            //    directory at `~/Library/Application Support/Pouch/`
            //    doesn't exist yet on first launch; on Windows prod the
            //    new `%APPDATA%\Pouch\` is also empty for fresh installs.
            //    Copy the bundled sample (hook.conf.toml + inject/) out of
            //    the platform `resource_dir()/sample/` so the resolver
            //    chain in step 2 / `config::load` finds defaults to read.
            //    No-op on dev builds.
            bootstrap::bootstrap_user_dir(app.handle());

            // 1a. Load config (now that bootstrap, if applicable, has
            //     populated the user-data dir).
            let cfg = config::load();
            tracing::info!(
                target: "hook",
                "[startup] startup_urls = {} entrie(s)",
                cfg.startup_urls.len()
            );
            tracing::info!(
                target: "hook",
                "[startup] cache root = {}",
                cache_store::cache_root().display()
            );

            // Cache the resolved window dimensions so the Cmd+N "New Window"
            // handler — which only has `&AppHandle`, not the original
            // `Config` — applies the same default / maximized / fullscreen /
            // fixed-size mode to runtime-spawned extra windows that the main
            // window and the startup_urls array use. See
            // `dialog::cache_window_dimensions` for the storage rationale.
            dialog::cache_window_dimensions(cfg.window_dimensions);

            // 1b. Pre-webview platform setup. No-op today on every supported
            //    platform (see hook/platform/mod.rs); kept as a slot for
            //    future global-scope hooks.
            hook::platform::install_global()?;

            // 1c. MITM proxy (macOS only). Started before any webview is
            //    built so `proxy_port()` is available when we apply the
            //    proxy to the WebviewWindowBuilder below. The proxy now
            //    handles every macOS network interception responsibility
            //    (cache_store / ignore_filter / cookie / POST body / wss);
            //    the legacy NSURLProtocol path has been removed.
            //
            // 1d. CA-trust gate (macOS only). After `start()` has
            //    materialised the CA on disk, prompt the user via NSAlert
            //    if it isn't yet trusted by the login keychain and shell out
            //    to `security add-trusted-cert` on consent. On user-decline
            //    or install failure we show one final explanation alert and
            //    exit — mirroring the existing "no startup URL → exit"
            //    branches below; we use `process::exit(1)` (non-zero) so
            //    the user / launcher can distinguish trust-required from
            //    plain user-cancel.
            #[cfg(target_os = "macos")]
            {
                if let Err(e) = mitm::start() {
                    tracing::error!(target: "hook", "[mitm] start failed: {e}");
                } else if let Err(e) = mitm::ensure_ca_trusted() {
                    tracing::error!(target: "hook", "[mitm] CA trust required: {e}");
                    mitm::show_trust_quit_alert(&e.to_string());
                    std::process::exit(1);
                }
            }

            // 2. Scan inject/ rules. Editing files under inject/ at
            //    runtime is picked up on the next Cmd+R via a clean
            //    `app.restart()` (see [`reload_from_config`] doc /
            //    README §2.5).
            let rules = inject::scan_inject_dir();
            let dispatcher = inject::build_dispatcher_js(&rules);
            tracing::info!(
                target: "hook",
                "[main-window] inject rules = {} (dispatcher {} attached)",
                rules.len(),
                if dispatcher.is_some() { "WILL be" } else { "will NOT be" },
            );

            // Stash the dispatcher in Tauri state so every window-creation
            // path — startup tail, Cmd+N, and the `on_new_window` callback
            // that handles `window.open` / `<a target=_blank>` /
            // `<form target=_blank>` — sees the same source without threading
            // it through signatures. See `dialog::DispatcherState` doc for
            // the rationale.
            app.manage(dialog::DispatcherState(dispatcher.clone()));

            // 3. Build the main webview + any extra startup windows from
            //    `cfg.startup_urls`. The first valid entry becomes the main
            //    window (label "main" — hard-wired because the Windows hook
            //    installation `hook::platform::windows::install_for_webview`
            //    looks the main webview up by that label); subsequent valid
            //    entries become extra windows with auto-allocated labels.
            //
            //    Empty resolved list → prompt the user via NSAlert for a
            //    single URL. Cancel exits the process; otherwise the typed
            //    URL becomes the main window. Non-macOS builds fall back to
            //    the historical default URL because `dialog::prompt_initial_url`
            //    is macOS-only.
            if cfg.startup_urls.is_empty() {
                let entered = {
                    #[cfg(target_os = "macos")]
                    {
                        dialog::prompt_initial_url()
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        tracing::warn!(
                            target: "hook",
                            "[startup] startup_urls is empty and NSAlert prompt is macOS-only; \
                             populate hook.conf.toml -> startup_urls to launch on non-macOS."
                        );
                        None::<String>
                    }
                };
                let Some(raw) = entered else {
                    tracing::info!(
                        target: "hook",
                        "[startup] no URL provided; exiting"
                    );
                    std::process::exit(0);
                };
                let trimmed = raw.trim();
                let url: url::Url = trimmed.parse().map_err(|e| {
                    tracing::error!(
                        target: "hook",
                        "[main-window] entered URL {:?} did not parse: {}",
                        trimmed, e
                    );
                    tauri::Error::InvalidUrl(e)
                })?;
                if url.scheme() != "http" && url.scheme() != "https" {
                    tracing::error!(
                        target: "hook",
                        "[main-window] entered URL is not http(s); exiting: {}",
                        url
                    );
                    std::process::exit(0);
                }
                create_main_window_with_url(
                    app,
                    url,
                    cfg.window_dimensions,
                    dispatcher.as_deref(),
                )?;
            } else {
                for (i, url_str) in cfg.startup_urls.iter().enumerate() {
                    // We pre-validated http(s) prefix at config load time,
                    // but `url::Url::parse` can still reject malformed
                    // values (e.g. `https://`). Skip those with a warn
                    // rather than crashing the whole launch.
                    let url: url::Url = match url_str.parse() {
                        Ok(u) => u,
                        Err(e) => {
                            tracing::warn!(
                                target: "hook",
                                "[startup] startup_urls[{}] parse failed for {:?}: {}",
                                i, url_str, e
                            );
                            continue;
                        }
                    };
                    if i == 0 {
                        create_main_window_with_url(
                            app,
                            url,
                            cfg.window_dimensions,
                            dispatcher.as_deref(),
                        )?;
                    } else {
                        let label = dialog::next_window_label();
                        if let Err(e) = dialog::open_extra_window(
                            app.handle(),
                            &label,
                            url,
                            cfg.window_dimensions,
                        ) {
                            tracing::warn!(
                                target: "hook",
                                "[startup] failed to create extra window {label}: {e}"
                            );
                        }
                    }
                }

                // Defensive: if every entry failed parsing above, we never
                // built a "main" window. Fall through to the prompt path so
                // the user can rescue the launch instead of staring at a
                // dockless background process.
                if app.get_webview_window("main").is_none() {
                    tracing::warn!(
                        target: "hook",
                        "[startup] startup_urls had entries but none parsed; prompting user"
                    );
                    let entered = {
                        #[cfg(target_os = "macos")]
                        {
                            dialog::prompt_initial_url()
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            None::<String>
                        }
                    };
                    let Some(raw) = entered else {
                        tracing::info!(
                            target: "hook",
                            "[startup] no URL provided; exiting"
                        );
                        std::process::exit(0);
                    };
                    let trimmed = raw.trim();
                    let url: url::Url = trimmed.parse().map_err(|e| {
                        tracing::error!(
                            target: "hook",
                            "[main-window] entered URL {:?} did not parse: {}",
                            trimmed, e
                        );
                        tauri::Error::InvalidUrl(e)
                    })?;
                    if url.scheme() != "http" && url.scheme() != "https" {
                        tracing::error!(
                            target: "hook",
                            "[main-window] entered URL is not http(s); exiting: {}",
                            url
                        );
                        std::process::exit(0);
                    }
                    create_main_window_with_url(
                        app,
                        url,
                        cfg.window_dimensions,
                        dispatcher.as_deref(),
                    )?;
                }
            }

            // 4. Post-webview platform setup (Windows WebView2
            //    WebResourceRequested handler; no-op on macOS). Runs once
            //    after the main window exists regardless of which startup
            //    branch above produced it.
            if let Err(e) = hook::platform::install_for_webview(app.handle()) {
                tracing::error!(
                    target: "hook",
                    "[startup] install_for_webview failed: {}",
                    e
                );
            }

            // 5. Silent update check ~5s after startup, then every 24h
            //    while the app is running. The initial 5-second sleep
            //    keeps the first check well clear of first-window paint
            //    and the macOS MITM warm-up; the 24h tick after that
            //    means long-lived sessions also notice fresh releases
            //    (typical for users who park Pouch open for days).
            //    The task itself is gated on `is_installed_layout()` +
            //    `[updater] auto_check` *every* iteration, so toggling
            //    `auto_check = false` in `hook.conf.toml` is honoured
            //    without restart on the next 24h tick (and during the
            //    initial check too). Dev / non-installed runs no-op.
            //    See `updater::check_silent` for the full bail-out chain
            //    and the macOS vs Windows split inside.
            let updater_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                loop {
                    updater::check_silent(updater_handle.clone()).await;
                    // 24h = 86_400 s. We don't use a richer scheduler
                    // (cron / dispatch_after) because the precision
                    // demanded here is "roughly once a day" — drift
                    // from machine sleep / suspend is harmless.
                    tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
                }
            });

            Ok(())
        })
        .build(tauri::generate_context!());

    match build_result {
        Ok(app) => {
            use std::sync::atomic::{AtomicBool, Ordering};
            static EXITING: AtomicBool = AtomicBool::new(false);

            app.run(|_app_handle, event| {
                // skip MainEventsCleared — a noise event that fires every frame, otherwise the trace log gets drowned
                match &event {
                    tauri::RunEvent::MainEventsCleared => {}
                    _ => tracing::trace!(target: "hook", "[runevent] {:?}", event),
                }
                if let tauri::RunEvent::ExitRequested { code, .. } = event {
                    // Tauri emits ExitRequested once all windows are closed (macOS does not auto-quit).
                    // The mitm-tokio (macOS) and hook-tokio (Windows) runtimes are both
                    // OnceLock — they never drop, cannot graceful-shutdown, and must be hard-killed.
                    // Calling std::process::exit directly bypasses Tauri's dispatch to avoid
                    // AppHandle::exit internally re-emitting ExitRequested into an infinite recursion
                    // (RuntimeRunEvent::ExitRequested -> RunEvent::ExitRequested -> callback
                    //  -> AppHandle::exit -> RuntimeRunEvent::ExitRequested ... 22 reproductions).
                    // The EXITING swap is defensive: even if the callback is dispatched concurrently it only runs once.
                    if !EXITING.swap(true, Ordering::SeqCst) {
                        std::process::exit(code.unwrap_or(0));
                    }
                }
            });
        }
        Err(e) => {
            tracing::error!(target: "hook", "tauri build failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Build the `"main"`-labelled `WebviewWindow` that anchors a Pouch launch.
/// Shared by every startup path that has to produce a main window — the
/// regular `cfg.startup_urls[0]` case, the empty-config NSAlert prompt
/// fallback, and the every-entry-failed defensive prompt — so the builder
/// chain (devtools / title-sync / page-load / window-mode / dispatcher
/// init-script) and the post-build wiring (initial set_title +
/// macOS titlebar accessory) live in exactly one place.
///
/// The label is hard-wired to `"main"` because Windows hook installation
/// (`hook::platform::windows::install_for_webview`) looks the main webview
/// up by that label — extra windows go through
/// [`dialog::open_extra_window`] instead, which assigns labels via
/// [`dialog::next_window_label`].
///
/// `dispatcher` is the optional `inject/*.js` rule dispatcher built by
/// [`inject::build_dispatcher_js`]; passed by reference so the same string
/// can be applied to multiple windows without cloning.
fn create_main_window_with_url(
    app: &tauri::App,
    url: url::Url,
    window_dimensions: WindowDimensions,
    dispatcher: Option<&str>,
) -> tauri::Result<WebviewWindow> {
    let url_for_log = url.to_string();
    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
        // Set the loading title at builder time so the NSWindow / HWND
        // is born with `⏳ Loading...` as its initial title — this
        // closes the visual gap between window creation and the first
        // post-build `set_title` call, where the user could otherwise
        // glimpse the default Tauri / label-derived title for a frame.
        // Builder-time `.title(...)` forwards to wry, which calls
        // `NSWindow.setTitle:` / `SetWindowTextW` before the window is
        // ordered front. The post-build `set_title` below is kept as a
        // redundant fallback in case `.title` silently no-ops on some
        // platform.
        .title(LOADING_TITLE)
        .resizable(true)
        // Enable the Web Inspector for both debug and release builds —
        // pouch is a hook-debugging tool, not a shrink-wrapped end-user
        // product. Pairs with the `tauri = { features = ["devtools"] }`
        // flag in Cargo.toml so the underlying `open_devtools` symbol
        // is compiled in for release as well.
        .devtools(true)
        // Tauri's own drag-drop handler is on by default and claims every
        // drag, so pages never see `dragenter` / `drop` and file inputs
        // ignore dropped files. Pouch doesn't use its events.
        .disable_drag_drop_handler()
        // Native bridge from WKWebView/WebView2's title KVO to the
        // Tauri window title. Fires on initial load AND on every
        // SPA-style `document.title = ...` mutation, so we don't need
        // a JS MutationObserver / IPC trampoline.
        .on_document_title_changed(|window, title| {
            if title.trim().is_empty() {
                return;
            }
            if let Err(e) = window.set_title(&title) {
                tracing::warn!(
                    target: "hook",
                    "[title-sync] set_title({:?}) failed: {}",
                    title,
                    e
                );
            }
        })
        .on_page_load(page_load_handler());

    // Apply the user-configured window dimensions. We always set
    // `fullscreen` and `maximized` explicitly (defaulting to false)
    // so mode switches in `hook.conf.toml` are deterministic
    // across launches — never depending on a previous build's
    // leftover state.
    //
    // Builder-time `.maximized(true)` is the cross-platform idiom
    // for "fill the work area" (excludes macOS menubar/dock and
    // Windows taskbar) — wry forwards it to NSWindow.zoom: /
    // ShowWindow(SW_MAXIMIZE) which both honour the OS work area
    // natively. See
    // <https://docs.rs/tauri/2.9.5/tauri/webview/struct.WebviewWindowBuilder.html#method.maximized>.
    //
    // We also chain `.inner_size(...)` on every branch (using
    // DEFAULT_WINDOW_{WIDTH,HEIGHT} when the user didn't pin an
    // explicit size) so the un-maximize / un-fullscreen gesture
    // restores the window to a sensible 1280x960 instead of wry's
    // 800x600 platform default.
    builder = match window_dimensions {
        WindowDimensions::Mode(WindowDimensionsMode::Default) => builder
            .fullscreen(false)
            .maximized(false)
            .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
        WindowDimensions::Mode(WindowDimensionsMode::Inherit) => apply_inherit_mode(builder),
        WindowDimensions::Mode(WindowDimensionsMode::Maximized) => builder
            .fullscreen(false)
            .maximized(true)
            .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
        WindowDimensions::Mode(WindowDimensionsMode::Fullscreen) => builder
            .fullscreen(true)
            .maximized(false)
            .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
        WindowDimensions::Size { width, height } if width > 0 && height > 0 => builder
            .fullscreen(false)
            .maximized(false)
            .inner_size(f64::from(width), f64::from(height)),
        WindowDimensions::Size { width, height } => {
            tracing::warn!(
                target: "hook",
                "[main-window] window size {{ width: {}, height: {} }} has a zero dimension; falling back to default (maximized)",
                width,
                height
            );
            builder
                .fullscreen(false)
                .maximized(true)
                .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        }
    };

    // Route the WKWebView's network stack through our local MITM proxy
    // on macOS. The proxy is started during `setup` (see the
    // `mitm::start()` call earlier in this file) and binds before any
    // webview is created, so `proxy_port()` is guaranteed to be `Some`
    // here. Windows webviews use WebView2's `WebResourceRequested` API
    // natively and never go through this path — see
    // `hook/platform/windows.rs`.
    #[cfg(target_os = "macos")]
    {
        builder = mitm::apply_proxy_to_builder(builder);
    }

    if let Some(js) = dispatcher {
        builder = builder.initialization_script_for_all_frames(js);
    }

    // Hook every webview-initiated new-window request — `window.open(url)`,
    // `<a target="_blank">`, and `<form target="_blank">` submissions — so
    // each becomes a full Pouch window (proxy + data store + inject) by
    // recursing through `dialog::open_extra_window`. See
    // `dialog::spawn_pouch_window_for_request` for the contract, including
    // the GET-vs-POST form behaviour notes.
    let app_for_cb = app.handle().clone();
    builder = builder.on_new_window(move |url, _features| {
        dialog::spawn_pouch_window_for_request(&app_for_cb, url)
    });

    let main_window = builder.build()?;
    tracing::debug!(
        target: "hook",
        "[window] created label=main url={}",
        url_for_log
    );
    // Set the loading title prefix immediately on window creation so
    // the user sees feedback the moment the window appears — see the
    // builder-time `.title(...)` comment above for the reasoning.
    if let Err(e) = main_window.set_title(LOADING_TITLE) {
        tracing::warn!(
            target: "hook",
            "[startup] main window initial set_title(loading) failed: {e}"
        );
    }

    // macOS-only: drop three SF Symbol buttons into the right side of the
    // titlebar — Reveal Folder / Reload / Open DevTools. Failures here are
    // non-fatal (we still have the menubar entries).
    #[cfg(target_os = "macos")]
    if let Some(window) = app.get_webview_window("main") {
        if let Err(e) = titlebar::install_titlebar_accessory(app.handle(), &window) {
            tracing::warn!(
                target: "hook",
                "[startup] titlebar accessory install failed: {}",
                e
            );
        }
    }

    #[cfg(target_os = "macos")]
    if let Err(e) = drag_drop::use_webkit_drag_handling(&main_window) {
        tracing::warn!(
            target: "hook",
            "[startup] handing drag-and-drop to WebKit failed: {e}"
        );
    }

    // Cross-platform: attach the resize/move debounced state-saver so any
    // window-shape change ends up persisted in `storage.db` for the next
    // session's `window_dimensions: "inherit"` restore.
    install_window_state_listener(&main_window);

    Ok(main_window)
}

/// Apply `WindowDimensions::Mode(Inherit)` to a `WebviewWindowBuilder`:
/// load the persisted [`storage::WindowState`] from `storage.db` and
/// re-apply its position / size / maximised / fullscreen mode. Falls back to
/// the `Default` mode geometry (1280x960, not maximised, not fullscreen)
/// when no state has been recorded yet — typical on first launch, also the
/// path taken when `storage.db` is corrupt or unreadable (see
/// [`storage::load_window_state`] failure-mode contract).
///
/// Shared by the main-window builder in `create_main_window_with_url` and
/// the extra-window builder in [`crate::dialog::open_extra_window`] so both
/// resolve `Inherit` identically — every startup window opens at the same
/// last-session geometry. (Multi-window users with `Inherit` therefore see
/// every window stack at the same recorded position; this matches how the
/// other modes — Default / Maximized / Fullscreen / Size — also apply
/// uniformly to every startup window.)
pub(crate) fn apply_inherit_mode<R: tauri::Runtime, M: Manager<R>>(
    builder: WebviewWindowBuilder<'_, R, M>,
) -> WebviewWindowBuilder<'_, R, M> {
    match storage::load_window_state() {
        Some(state) if state.width > 0 && state.height > 0 => builder
            .position(f64::from(state.x), f64::from(state.y))
            .inner_size(f64::from(state.width), f64::from(state.height))
            .maximized(state.maximized)
            .fullscreen(state.fullscreen),
        _ => {
            // First launch / missing / zero-dim state → match the `Default`
            // mode baseline. Logged at debug because it's the expected
            // first-run path, not an error.
            tracing::debug!(
                target: "hook",
                "[window-state] inherit mode: no recorded state, falling back to default 1280x960"
            );
            builder
                .fullscreen(false)
                .maximized(false)
                .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        }
    }
}

/// Process-wide version counter for the debounced state-save scheduler.
/// Every `Resized` / `Moved` event bumps this counter and spawns a 1-second
/// sleep task; on wake-up the task only writes to disk if its captured
/// version is still the latest, otherwise a newer event has superseded it.
/// `AtomicU64` is overkill for the wraparound risk (we'd need ~5e11 events
/// per session to wrap) but it's the simplest "always-fresh ticket" the
/// debouncer needs and costs nothing.
static SAVE_VERSION: AtomicU64 = AtomicU64::new(0);

/// Debounce interval for the `Resized` / `Moved` → save pipeline. One second
/// is comfortably longer than a typical drag-resize burst (the OS fires
/// dozens of events while the cursor is being dragged) so we end up writing
/// once after the gesture completes, never mid-drag.
const SAVE_DEBOUNCE: Duration = Duration::from_secs(1);

/// Hook the per-window resize / move events so the geometry ends up
/// persisted in `storage.db` for the next session's
/// `window_dimensions: "inherit"` restore. Cross-platform — runs on every
/// supported platform, not just macOS — so Windows users also benefit from
/// the inherit mode.
///
/// Implementation note: every `WebviewWindow` already has a
/// `tauri::WindowEvent` listener attached on macOS via
/// [`crate::titlebar::install_titlebar_accessory`] (for the `Destroyed`
/// cleanup path). Tauri's `on_window_event` is **additive** — multiple
/// listeners can be registered against the same window and all fire — so
/// adding a second listener here doesn't disturb the existing one.
pub(crate) fn install_window_state_listener(window: &WebviewWindow) {
    let win = window.clone();
    let label = window.label().to_string();
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(_) | WindowEvent::Moved(_) => {
            schedule_save_state(&win, &label);
        }
        _ => {}
    });
}

/// Schedule a 1-second-debounced save of `window`'s current geometry. Called
/// from the `Resized` / `Moved` event listener. Multi-window safe: every
/// window's listener feeds the same global [`SAVE_VERSION`] counter, so a
/// burst of events from any combination of windows collapses to a single
/// save after the burst quiesces — and the save reflects whichever window
/// fired the **last** event in the burst, which matches the design
/// contract that all windows share one persisted state.
fn schedule_save_state(window: &WebviewWindow, label: &str) {
    let my_version = SAVE_VERSION.fetch_add(1, Ordering::SeqCst) + 1;
    let window = window.clone();
    let label = label.to_string();

    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(SAVE_DEBOUNCE).await;
        // Bail out if a newer event came in while we were sleeping — the
        // newer task's eventual wake-up will write the up-to-date state.
        if SAVE_VERSION.load(Ordering::SeqCst) != my_version {
            return;
        }
        let state = match capture_window_state(&window) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: "hook",
                    "[window-state] capture for label={label} failed: {e}"
                );
                return;
            }
        };
        tracing::trace!(
            target: "hook",
            "[window-state] save label={label} state={state:?}"
        );
        // Hop the disk write off the async runtime — `save_window_state`
        // does sync `std::fs` I/O which is fine on the current
        // tokio::rt-multi-thread runtime, but `spawn_blocking` still keeps
        // the worker pool unblocked for any other task. The error path
        // (rare — unlikely the runtime would fail to spawn here) just
        // logs and moves on; window-state persistence is a UX nicety.
        if let Err(e) = tauri::async_runtime::spawn_blocking(move || {
            storage::save_window_state(state);
        })
        .await
        {
            tracing::warn!(
                target: "hook",
                "[window-state] spawn_blocking save for label={label} failed: {e}"
            );
        }
    });
}

/// Snapshot the current geometry / mode of `window` into a
/// [`storage::WindowState`]. Returns `Err` if any of the underlying Tauri
/// calls fails — `outer_position` / `inner_size` round-trip through the
/// platform window manager and can return an error if the window has been
/// destroyed mid-flight (rare but possible: an `is_*` query racing the
/// `Destroyed` event). On error the caller logs and skips the save.
///
/// `is_maximized` / `is_fullscreen` use `unwrap_or(false)` rather than
/// propagating their errors because a failed query for those bits is
/// strictly less useful than recording position/size with the mode bits
/// set to `false` (the next inherit will then just open at the recorded
/// size, which is the right user-visible behaviour even if the actual
/// query failed).
fn capture_window_state(window: &WebviewWindow) -> tauri::Result<WindowState> {
    let pos = window.outer_position()?;
    let size = window.inner_size()?;
    let maximized = window.is_maximized().unwrap_or(false);
    let fullscreen = window.is_fullscreen().unwrap_or(false);
    Ok(WindowState {
        x: pos.x,
        y: pos.y,
        width: size.width,
        height: size.height,
        maximized,
        fullscreen,
    })
}

/// Reload by restarting the application. `hook.conf.toml` and
/// `inject/*.js` are re-read on the fresh launch, so any user edits take
/// effect predictably without ad-hoc in-process state-swapping. Visually
/// presents as a brief flicker, comparable to a webview rebuild but with
/// far simpler semantics — see README §2.5.
///
/// [`AppHandle::restart`] is documented as `-> !` (never returns; the
/// process is replaced), so no result handling is required at the call
/// site.
///
/// macOS-only because both call sites (the View → Reload menu entry and
/// the titlebar accessory's reload button) are macOS-only; Windows
/// doesn't ship a window menu or titlebar accessory.
#[cfg(target_os = "macos")]
pub fn reload_from_config(app: &AppHandle) {
    tracing::info!(
        target: "hook",
        "[reload] restarting application to apply new config"
    );
    app.restart();
}

/// Stable equivalent of `Manager::get_focused_window` (which lives behind
/// the `unstable` Cargo feature). Iterates the small `webview_windows()`
/// map and returns the first window whose `is_focused()` is `Ok(true)`.
/// Returns `None` if no window is focused (e.g. focus is in another app)
/// or if every `is_focused()` call errored.
///
/// macOS-only because today its only caller is the F12 / Open DevTools
/// menu handler in the macOS-only `.on_menu_event(...)` block.
#[cfg(target_os = "macos")]
fn focused_webview_window(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    app.webview_windows()
        .into_values()
        .find(|w| w.is_focused().unwrap_or(false))
}

/// Page-load callback factory shared by the main window builder and the
/// extra-window helper in [`crate::dialog::open_extra_window`]. Wires the
/// "loading" UI on both axes:
///
/// - **Window title**: prefixes with `⏳ Loading...` on `PageLoadEvent::Started`
///   so users immediately see the navigation is in flight, even before the
///   first paint. On `PageLoadEvent::Finished` we set a sensible host-derived
///   fallback so the prefix doesn't linger if the upstream page never sets
///   a `<title>`; if the page does set one, the existing
///   [`tauri::webview::WebviewWindowBuilder::on_document_title_changed`]
///   listener naturally overrides this fallback.
/// - **macOS titlebar spinner**: starts / stops a small `NSProgressIndicator`
///   alongside the existing reveal / reload / devtools buttons via
///   [`crate::titlebar::set_loading`]. cfg-gated to macOS — non-macOS builds
///   only get the title prefix.
///
/// `on_page_load` is a `WebviewWindowBuilder` method (i.e. registered at
/// build time, not after `.build()`), so the helper returns a closure that
/// the caller plugs into the builder chain.
pub(crate) fn page_load_handler(
) -> impl Fn(WebviewWindow, tauri::webview::PageLoadPayload<'_>) + Send + Sync + 'static {
    |window, payload| {
        match payload.event() {
            PageLoadEvent::Started => {
                if let Err(e) = window.set_title(LOADING_TITLE) {
                    tracing::warn!(
                        target: "hook",
                        "[page-load] set_title(loading) failed: {e}"
                    );
                }
                #[cfg(target_os = "macos")]
                titlebar::set_loading(window.label(), true);
            }
            PageLoadEvent::Finished => {
                #[cfg(target_os = "macos")]
                titlebar::set_loading(window.label(), false);
                // Host-derived fallback only when the page never produced
                // its own `<title>`. The `on_document_title_changed`
                // listener fires during HTML head parsing (well before
                // `Finished`, which is `didFinishNavigation` /
                // WebView2 `NavigationCompleted` — i.e. after every
                // synchronously-loaded subresource), so by the time we
                // get here the window title has *already* been swapped
                // to the real `<title>` for any normal site. Detecting
                // that via the LOADING_TITLE marker — rather than
                // unconditionally overwriting — preserves the real
                // title; previously this arm clobbered every page's
                // `<title>` back to the bare host (e.g. "github.com")
                // because `Finished` ran last and won.
                let still_loading = window
                    .title()
                    .map(|t| t.starts_with(LOADING_TITLE))
                    .unwrap_or(false);
                if !still_loading {
                    return;
                }
                let fallback = payload
                    .url()
                    .host_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Pouch".to_string());
                if let Err(e) = window.set_title(&fallback) {
                    tracing::warn!(
                        target: "hook",
                        "[page-load] set_title(fallback {:?}) failed: {e}",
                        fallback
                    );
                }
            }
        }
    }
}

/// Initialise the global tracing subscriber.
///
/// Reads `TAURI_HOOK_LOG` (application targets only) and falls back to
/// `hook=info,pouch_lib=info,pouch=info`. Set `POUCH_LOG_FILTER` for a raw
/// advanced `EnvFilter` when dependency logs are explicitly needed. Using
/// `try_init` so a host application that already installed a subscriber
/// (tests, embedding) doesn't panic.
fn init_tracing() {
    // Per-layer filtering: EnvFilter (TAURI_HOOK_LOG) gates only the fmt
    // layer, so user-supplied filters like `hook=debug` don't accidentally
    // suppress events the LearnerLayer needs. LearnerLayer does its own
    // target/level filtering inside on_event.
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    let env_filter = tracing_filter_from_env();
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_timer(ChronoLocal::new("%Y-%m-%d %H:%M:%S".to_string()))
        .with_filter(env_filter);

    let registry = tracing_subscriber::registry().with(fmt_layer);
    // LearnerLayer does its own target+level filtering inside on_event; an outer with_filter
    // (Targets) was empirically shown to cause on_event to receive no events at all, so it is no longer wrapped.
    #[cfg(target_os = "macos")]
    let registry = registry.with(crate::mitm::LearnerLayer);
    let _ = registry.try_init();
}

fn tracing_filter_from_env() -> EnvFilter {
    if let Ok(raw_filter) = std::env::var("POUCH_LOG_FILTER") {
        if let Ok(filter) = EnvFilter::try_new(raw_filter.trim()) {
            return filter;
        }
        tracing::warn!(
            target: "hook",
            "invalid POUCH_LOG_FILTER ignored; falling back to TAURI_HOOK_LOG application filter"
        );
    }

    let filter = app_log_filter_directives(std::env::var("TAURI_HOOK_LOG").ok().as_deref());
    EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new(DEFAULT_APP_LOG_FILTER))
}

fn app_log_filter_directives(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return DEFAULT_APP_LOG_FILTER.to_string();
    };

    if is_level_directive(raw) {
        return app_targets_at(raw);
    }

    let mut directives = Vec::new();
    for token in raw
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        if is_level_directive(token) {
            directives.push(app_targets_at(token));
        } else if is_app_target_directive(token) {
            directives.push(token.to_string());
        }
    }

    if directives.is_empty() {
        DEFAULT_APP_LOG_FILTER.to_string()
    } else {
        directives.join(",")
    }
}

fn app_targets_at(level: &str) -> String {
    APP_LOG_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn is_level_directive(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "off" | "error" | "warn" | "info" | "debug" | "trace"
    )
}

fn is_app_target_directive(value: &str) -> bool {
    let target = value
        .split_once('=')
        .map(|(target, _)| target)
        .unwrap_or(value);
    let target = target
        .split_once('[')
        .map(|(target, _)| target)
        .unwrap_or(target)
        .trim();

    APP_LOG_TARGETS
        .iter()
        .any(|app_target| target == *app_target || target.starts_with(&format!("{app_target}::")))
}

#[cfg(test)]
mod tracing_filter_tests {
    use super::{app_log_filter_directives, DEFAULT_APP_LOG_FILTER};
    use tracing_subscriber::EnvFilter;

    #[test]
    fn default_filter_is_application_scoped() {
        let filter = app_log_filter_directives(None);

        assert_eq!(filter, DEFAULT_APP_LOG_FILTER);
        EnvFilter::try_new(filter).expect("default app log filter should parse");
    }

    #[test]
    fn bare_level_expands_to_application_targets_only() {
        let filter = app_log_filter_directives(Some("debug"));

        assert_eq!(filter, "hook=debug,pouch_lib=debug,pouch=debug");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        assert!(!filter.contains("tokio_util"));
        EnvFilter::try_new(filter).expect("expanded bare level should parse");
    }

    #[test]
    fn application_directive_does_not_enable_dependency_targets() {
        let filter = app_log_filter_directives(Some("hook=trace"));

        assert_eq!(filter, "hook=trace");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        assert!(!filter.contains("tokio_util"));
        EnvFilter::try_new(filter).expect("hook directive should parse");
    }

    #[test]
    fn tauri_hook_log_drops_dependency_frame_directives() {
        let filter = app_log_filter_directives(Some("hook=trace,h2::codec=debug,hyper=trace"));

        assert_eq!(filter, "hook=trace");
        assert!(!filter.contains("h2"));
        assert!(!filter.contains("hyper"));
        EnvFilter::try_new(filter).expect("sanitized app log filter should parse");
    }

    #[test]
    fn dependency_only_tauri_hook_log_falls_back_to_app_default() {
        let filter = app_log_filter_directives(Some("h2::codec=debug,tokio_util=trace"));

        assert_eq!(filter, DEFAULT_APP_LOG_FILTER);
        EnvFilter::try_new(filter).expect("fallback app log filter should parse");
    }
}

/// Install a process-wide panic hook that funnels panics through `tracing`
/// (target `hook`, level `error`) so panics on background threads —
/// `mitm-tokio` workers (macOS) / `hook-tokio` workers (Windows), Tauri
/// event listeners, the WebView2 `WebResourceRequested` handler — surface
/// in the standard log stream instead of being silently swallowed when the
/// default hook's stderr message races with the close path. Keeps the
/// panic location/payload but does **not** abort: matches the default
/// hook's "log + unwind" semantics.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        tracing::error!(target: "hook", "[panic] {info}");
    }));
}
