//! Pouch — library entry point.
//!
//! [`run`] sets everything up in this order: user data, `hook.conf.toml`, the
//! proxy and its certificate (macOS), the `inject/` rules, and then one window
//! per startup address (see [`window`]). There is no front-end of our own:
//! every window goes straight to a website.
//!
//! Requests are intercepted by the proxy on macOS (`mitm`) and by a WebView2
//! handler on Windows ([`hook::platform`]).

pub mod bootstrap;
pub mod cache_store;
pub mod config;
pub mod dialog;
pub mod hook;
pub mod http_fetcher;
pub mod inject;
pub mod migrate;
#[cfg(target_os = "macos")]
mod mitm;
#[cfg(target_os = "macos")]
mod recent;
pub mod storage;
#[cfg(target_os = "macos")]
mod titlebar;
pub mod updater;
pub mod util;
#[cfg(target_os = "macos")]
mod webkit;
mod window;

#[cfg(target_os = "macos")]
use tauri::menu::{
    AboutMetadata, MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder,
};
#[cfg(target_os = "macos")]
use tauri::AppHandle;
use tauri::{Manager, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::util::{DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH};
use tracing_subscriber::{fmt::time::LocalTime, EnvFilter};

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

pub fn run() {
    init_tracing();
    install_panic_hook();

    let builder = tauri::Builder::default();

    // macOS-only: the updater plugin, registered before the menu / setup hooks
    // so `app.updater()` is available by the time the silent check task
    // (spawned in `setup`) wakes up. Configured via
    // `tauri.conf.json -> plugins.updater` and gated by the
    // `hook.conf.toml -> [updater]` section read inside
    // `updater::check_silent`.
    #[cfg(target_os = "macos")]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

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
                .undo()
                .redo()
                .separator()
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
                // Another app may have the focus while the menu is used, so
                // any window will do if none has it.
                let windows = app.webview_windows();
                let focused = windows.values().find(|w| w.is_focused().unwrap_or(false));
                if let Some(window) = focused.or_else(|| windows.values().next()) {
                    titlebar::toggle_devtools(window);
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
            // runtime because it talks to the network and waits for answers.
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

            // 1b. MITM proxy (macOS only). Started before any webview is
            //    built so `proxy_port()` is available when we apply the
            //    proxy to the WebviewWindowBuilder below. The proxy now
            //    handles every macOS network interception responsibility
            //    (cache_store / ignore_filter / cookie / POST body / wss);
            //    the legacy NSURLProtocol path has been removed.
            //
            // 1c. CA-trust gate (macOS only). After `start()` has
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
                "[startup] inject rules = {} (dispatcher {} attached)",
                rules.len(),
                if dispatcher.is_some() { "WILL be" } else { "will NOT be" },
            );
            app.manage(window::Settings::new(cfg.window_dimensions, dispatcher));

            // 3. Open a window for every address in `cfg.startup_urls`.
            //
            //    Empty resolved list → prompt the user via NSAlert for a
            //    single URL. Cancel exits the process. Windows has no prompt
            //    (`dialog::prompt_initial_url` is macOS-only) and exits too.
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
                        "[startup] entered URL {:?} did not parse: {}",
                        trimmed, e
                    );
                    tauri::Error::InvalidUrl(e)
                })?;
                if url.scheme() != "http" && url.scheme() != "https" {
                    tracing::error!(
                        target: "hook",
                        "[startup] entered URL is not http(s); exiting: {}",
                        url
                    );
                    std::process::exit(0);
                }
                window::open(app.handle(), url)?;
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
                    if let Err(e) = window::open(app.handle(), url) {
                        tracing::error!(target: "hook", "[startup] no window: {e}");
                    }
                }

                // Defensive: if every entry failed parsing above, we never
                // built a window. Fall through to the prompt path so the user
                // can rescue the launch instead of staring at a dockless
                // background process.
                if app.webview_windows().is_empty() {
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
                            "[startup] entered URL {:?} did not parse: {}",
                            trimmed, e
                        );
                        tauri::Error::InvalidUrl(e)
                    })?;
                    if url.scheme() != "http" && url.scheme() != "https" {
                        tracing::error!(
                            target: "hook",
                            "[startup] entered URL is not http(s); exiting: {}",
                            url
                        );
                        std::process::exit(0);
                    }
                    window::open(app.handle(), url)?;
                }
            }

            // 4. Silent update check ~5s after startup, then every 24h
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

/// Where the last window was, for `Inherit`.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, Copy)]
struct WindowState {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
    fullscreen: bool,
}

const WINDOW_STATE: &str = "window_state";

/// Apply `WindowDimensions::Mode(Inherit)` to a `WebviewWindowBuilder`:
/// load the persisted [`WindowState`] from `storage.db` and
/// re-apply its position / size / maximised / fullscreen mode. Falls back to
/// the `Default` mode geometry (1280x960, not maximised, not fullscreen)
/// when no state has been recorded yet — typical on first launch, also the
/// path taken when `storage.db` is corrupt or unreadable (see
/// [`storage::get`] failure-mode contract).
///
/// (Multi-window users with `Inherit` see every window stack at the same
/// recorded position; this matches how the other modes — Default / Maximized /
/// Fullscreen / Size — also apply uniformly to every window.)
pub(crate) fn apply_inherit_mode<R: tauri::Runtime, M: Manager<R>>(
    builder: WebviewWindowBuilder<'_, R, M>,
) -> WebviewWindowBuilder<'_, R, M> {
    match storage::get::<WindowState>(WINDOW_STATE) {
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
            storage::set(WINDOW_STATE, &state);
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
/// [`WindowState`]. Returns `Err` if any of the underlying Tauri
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
        .with_timer(LocalTime::new(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second]"
        )))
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
